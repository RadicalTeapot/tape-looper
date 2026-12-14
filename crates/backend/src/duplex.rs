//! What runs inside the two device callbacks of a two-stream backend (WASAPI), with no platform types,
//! so it can be tested without audio hardware.
//!
//! - [`InputSide`] runs in the input device's callback. It converts the device's samples to `f32`,
//!   pushes them into the [bridge](crate::bridge), and measures the input device's own latency (from a
//!   sample being captured to the callback that delivers it).
//! - [`OutputSide`] runs in the output device's callback. It cuts the device's request into blocks of at
//!   most `max_block_frames`, pulls input for each block from the bridge, calls the app's [`Process`],
//!   and interleaves the result into the device buffer. It also detects output dropouts that a late
//!   callback caused, and publishes the round-trip latency.
//!
//! Timestamps are seconds on one clock shared by both callbacks (on Windows, the performance counter
//! that WASAPI timestamps use). Neither side trusts the timestamps of its first few callbacks: see
//! [`WARM_UP_CALLBACKS`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Process;
use crate::bridge::{BridgeInput, BridgeOutput};
use crate::process::{Planar, call_process};
use crate::stream::{LATE_CALLBACK_US, Latency, Monitor};

/// Time constant of the smoothing on latency measurements, in seconds.
const LATENCY_SMOOTHING_SECONDS: f64 = 1.0;
/// A playback timestamp this much later than the previous block predicts means the device played
/// silence in between, if the callback was late by as much (see [`OutputSide::render`]).
const XRUN_TOLERANCE_SECONDS: f64 = 0.002;
/// Device callbacks at start whose timestamps are not trusted. WASAPI runs the first callbacks before
/// the device clock has started, so their timestamps are wrong: on a Realtek output the playback
/// timestamps read 0 ms, then 22 ms, then a steady 31.6 ms, and the first input packet's capture
/// timestamp reads 0. One input timestamp of 0 puts the input latency average hours off and hands
/// the bridge a push at time 0.
///
/// So the input side drops its first packets (40 ms of audio at start) and the output side plays its
/// first buffers with silent inputs, without dropout checks or latency measurement.
const WARM_UP_CALLBACKS: u32 = 4;
/// Input samples converted per push. A WASAPI packet is one device period (about 10 ms), far below this.
const INPUT_SCRATCH_FRAMES: usize = 8192;

/// The input device's own latency in seconds, measured on the input side and read on the output side.
/// Holds `f64` bits; NaN until the first input callback.
pub(crate) struct SharedSeconds(AtomicU64);

impl SharedSeconds {
    pub(crate) fn unknown() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(f64::NAN.to_bits())))
    }

    fn store(&self, seconds: f64) {
        self.0.store(seconds.to_bits(), Ordering::Relaxed);
    }

    fn load(&self) -> Option<f64> {
        let seconds = f64::from_bits(self.0.load(Ordering::Relaxed));
        (!seconds.is_nan()).then_some(seconds)
    }
}

/// The input device callback's work. See the [module docs](self).
pub(crate) struct InputSide {
    bridge: BridgeInput,
    device_channels: usize,
    rate: f64,
    scratch: Vec<f32>,
    device_latency: Option<f64>,
    shared_latency: Arc<SharedSeconds>,
    monitor: Arc<Monitor>,
    /// Packets left to drop before timestamps are trusted.
    warm_up: u32,
    /// When the previous packet's callback ran, and how long that packet lasted, in seconds.
    previous: Option<(f64, f64)>,
}

impl InputSide {
    /// Allocates the conversion buffer; call before audio starts. `monitor` is told when the warm-up
    /// ends (see [`Monitor::record_input_xrun`]).
    pub(crate) fn new(
        bridge: BridgeInput,
        device_channels: usize,
        rate: u32,
        shared_latency: Arc<SharedSeconds>,
        monitor: Arc<Monitor>,
    ) -> Self {
        Self {
            bridge,
            device_channels: device_channels.max(1),
            rate: f64::from(rate),
            scratch: vec![0.0; INPUT_SCRATCH_FRAMES * device_channels.max(1)],
            device_latency: None,
            shared_latency,
            monitor,
            warm_up: WARM_UP_CALLBACKS,
            previous: None,
        }
    }

    /// Handles one input packet: `data` is interleaved, `to_f32` converts one device sample. `callback`
    /// is when the callback ran, read from the clock as it starts (not a time the device reported,
    /// which can lag), and `capture` when the packet's first frame was captured, in seconds.
    /// The first [`WARM_UP_CALLBACKS`] packets are dropped. A packet whose callback comes more than
    /// [`LATE_CALLBACK_US`] after the previous packet's length is counted as late.
    pub(crate) fn capture<T: Copy>(
        &mut self,
        data: &[T],
        to_f32: impl Fn(T) -> f32,
        callback: f64,
        capture: f64,
    ) {
        let frames = data.len() / self.device_channels;
        if frames == 0 {
            return;
        }
        if self.warm_up > 0 {
            self.warm_up -= 1;
            if self.warm_up == 0 {
                self.monitor.mark_input_started();
            }
            return;
        }

        if let Some((previous, length)) = self.previous {
            let lateness = callback - previous - length;
            if lateness > late_seconds() {
                self.monitor.record_late_input(lateness);
            }
        }
        self.previous = Some((callback, frames as f64 / self.rate));

        // Latency of the packet's middle frame, so it averages over the packet like the bridge's own
        // latency does.
        let middle = capture + (frames as f64 - 1.0) / 2.0 / self.rate;
        let measured = callback - middle;
        let smoothing = (frames as f64 / self.rate / LATENCY_SMOOTHING_SECONDS).min(1.0);
        let latency = match self.device_latency {
            Some(previous) => previous + smoothing * (measured - previous),
            None => measured,
        };
        self.device_latency = Some(latency);
        self.shared_latency.store(latency);

        let chunk_samples = self.scratch.len();
        for chunk in data[..frames * self.device_channels].chunks(chunk_samples) {
            for (out, &sample) in self.scratch.iter_mut().zip(chunk) {
                *out = to_f32(sample);
            }
            self.bridge
                .push(&self.scratch[..chunk.len()], self.device_channels, callback);
        }
    }
}

/// The output device callback's work. See the [module docs](self).
pub(crate) struct OutputSide {
    process: Box<dyn Process>,
    /// `None` when the app asked for no inputs.
    bridge: Option<BridgeOutput>,
    inputs: Planar,
    outputs: Planar,
    device_channels: usize,
    rate: f64,
    max_block: usize,
    input_device_latency: Arc<SharedSeconds>,
    /// Smoothed output latency in seconds.
    output_latency: Option<f64>,
    /// When the next block should start playing if nothing dropped out.
    expected_playback: Option<f64>,
    /// When the previous callback ran.
    previous_callback: Option<f64>,
    /// Callbacks left before timestamps are trusted.
    warm_up: u32,
    monitor: Arc<Monitor>,
}

/// Everything [`OutputSide::new`] needs.
pub(crate) struct OutputSetup {
    pub(crate) process: Box<dyn Process>,
    pub(crate) bridge: Option<BridgeOutput>,
    /// Input channels handed to `process` (the bridge's channel count, or 0).
    pub(crate) input_channels: usize,
    /// Output channels handed to `process`.
    pub(crate) output_channels: usize,
    /// Channels the output device has.
    pub(crate) device_channels: usize,
    pub(crate) rate: u32,
    pub(crate) max_block: usize,
    pub(crate) input_device_latency: Arc<SharedSeconds>,
    pub(crate) monitor: Arc<Monitor>,
}

impl OutputSide {
    /// Allocates the planar buffers; call before audio starts.
    pub(crate) fn new(setup: OutputSetup) -> Self {
        Self {
            process: setup.process,
            bridge: setup.bridge,
            inputs: Planar::new(setup.input_channels, setup.max_block),
            outputs: Planar::new(setup.output_channels, setup.max_block),
            device_channels: setup.device_channels.max(1),
            rate: f64::from(setup.rate),
            max_block: setup.max_block.max(1),
            input_device_latency: setup.input_device_latency,
            output_latency: None,
            expected_playback: None,
            previous_callback: None,
            warm_up: WARM_UP_CALLBACKS,
            monitor: setup.monitor,
        }
    }

    /// Fills one device buffer. `data` is interleaved and arrives silent. `callback` is when the callback
    /// ran, read from the clock as it starts, and `playback` when the buffer's first frame will be
    /// heard, in seconds.
    ///
    /// A dropout is counted when this block starts playing later than the previous one ends (the
    /// device played silence in between) and this callback came at least that much later than one
    /// period after the previous one: the silence is ours. A callback more than [`LATE_CALLBACK_US`]
    /// late is counted as late either way. Gaps with on-time callbacks are not
    /// counted: a Bluetooth output's reported position stalls for about 250 ms while its link starts,
    /// so every block then seems to start a period late although audio flows (it is being queued, and
    /// the output latency grows by as much). Glitches inside a device or its driver are not seen.
    pub(crate) fn render(&mut self, data: &mut [f32], callback: f64, playback: f64) {
        let total = data.len() / self.device_channels;
        if total == 0 {
            return;
        }

        let warming_up = self.warm_up > 0;
        if warming_up {
            self.warm_up -= 1;
        } else {
            if let (Some(expected), Some(previous)) =
                (self.expected_playback, self.previous_callback)
            {
                let gap = playback - expected;
                let lateness = callback - previous - self.max_block as f64 / self.rate;
                if gap > XRUN_TOLERANCE_SECONDS && lateness + XRUN_TOLERANCE_SECONDS >= gap {
                    self.monitor.record_output_xrun(gap, lateness);
                }
                if lateness > late_seconds() {
                    self.monitor.record_late_output(lateness);
                }
            }
            self.publish_latency(callback, playback, total);
        }
        self.expected_playback = Some(playback + total as f64 / self.rate);
        self.previous_callback = Some(callback);

        let mut offset = 0;
        while offset < total {
            let frames = (total - offset).min(self.max_block);
            let now = callback + offset as f64 / self.rate;
            match self.bridge.as_mut() {
                Some(bridge) if !warming_up => bridge.pull(&mut self.inputs, frames, now),
                _ => self.inputs.silence(frames),
            }
            call_process(
                self.process.as_mut(),
                &self.inputs,
                &mut self.outputs,
                frames,
            );
            self.interleave(&mut data[offset * self.device_channels..], frames);
            offset += frames;
        }
    }

    /// Copies the first `frames` frames of the process outputs into the device buffer. Output channels
    /// the device lacks are dropped; device channels beyond the outputs stay silent.
    fn interleave(&self, device: &mut [f32], frames: usize) {
        let channels = self.outputs.channels().min(self.device_channels);
        for channel in 0..channels {
            let source = &self.outputs.channel(channel)[..frames];
            for (frame, &sample) in source.iter().enumerate() {
                device[frame * self.device_channels + channel] = sample;
            }
        }
    }

    fn publish_latency(&mut self, callback: f64, playback: f64, frames: usize) {
        let measured = playback - callback;
        let smoothing = (frames as f64 / self.rate / LATENCY_SMOOTHING_SECONDS).min(1.0);
        let output = match self.output_latency {
            Some(previous) => previous + smoothing * (measured - previous),
            None => measured,
        };
        self.output_latency = Some(output);

        let input = match (&self.bridge, self.input_device_latency.load()) {
            (Some(bridge), Some(device)) => device * self.rate + bridge.latency_frames(),
            _ => 0.0,
        };
        self.monitor.set_latency(Latency {
            input_frames: to_frames(input),
            output_frames: to_frames(output * self.rate),
        });
    }
}

/// [`LATE_CALLBACK_US`] in seconds.
fn late_seconds() -> f64 {
    f64::from(LATE_CALLBACK_US) / 1e6
}

fn to_frames(frames: f64) -> u32 {
    frames.round().clamp(0.0, f64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{BridgeConfig, bridge};
    use std::sync::Mutex;
    use std::time::Duration;

    const RATE: u32 = 48_000;

    fn monitor() -> Arc<Monitor> {
        Arc::new(Monitor::new(Duration::from_millis(10)))
    }

    /// A process that records the length of every block and writes `channel + 1` into each output.
    fn recording_process() -> (Arc<Mutex<Vec<usize>>>, Box<dyn Process>) {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&blocks);
        let process = move |_: &[&[f32]], outs: &mut [&mut [f32]]| {
            sink.lock().unwrap().push(outs[0].len());
            for (channel, out) in outs.iter_mut().enumerate() {
                out.fill(channel as f32 + 1.0);
            }
        };
        (blocks, Box::new(process))
    }

    fn output_only(
        process: Box<dyn Process>,
        output_channels: usize,
        device_channels: usize,
        monitor: Arc<Monitor>,
    ) -> OutputSide {
        OutputSide::new(OutputSetup {
            process,
            bridge: None,
            input_channels: 0,
            output_channels,
            device_channels,
            rate: RATE,
            max_block: 480,
            input_device_latency: SharedSeconds::unknown(),
            monitor,
        })
    }

    #[test]
    fn splits_large_device_buffers_into_blocks_of_at_most_max_block() {
        let (blocks, process) = recording_process();
        let mut side = output_only(process, 2, 2, monitor());
        let mut data = vec![0.0; 1100 * 2];
        side.render(&mut data, 0.0, 0.03);
        assert_eq!(*blocks.lock().unwrap(), vec![480, 480, 140]);
    }

    #[test]
    fn interleaves_into_a_device_with_more_channels() {
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 4, monitor());
        let mut data = vec![0.0; 3 * 4];
        side.render(&mut data, 0.0, 0.01);
        assert_eq!(data, [1.0, 2.0, 0.0, 0.0].repeat(3));
    }

    #[test]
    fn drops_outputs_the_device_lacks() {
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 1, monitor());
        let mut data = vec![0.0; 3];
        side.render(&mut data, 0.0, 0.01);
        assert_eq!(data, vec![1.0; 3]);
    }

    /// What a Realtek output reported when one callback stalled for 50 ms: the block after it starts
    /// 29 ms later than the previous one ends.
    #[test]
    fn a_late_callback_that_leaves_a_gap_counts_as_a_dropout() {
        let monitor = monitor();
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 2, Arc::clone(&monitor));
        let mut data = vec![0.0; 480 * 2];
        for k in 0..10 {
            let callback = k as f64 * 0.01;
            side.render(&mut data, callback, callback + 0.031);
        }
        assert_eq!(monitor.health().xruns, 0);
        // 50 ms late, and the device has only 10 ms left to play.
        let late = 0.09 + 0.06;
        side.render(&mut data, late, late + 0.010);
        assert_eq!(monitor.health().xruns, 1);
        // Catching up: back-to-back callbacks, no new gap.
        side.render(&mut data, late + 0.001, late + 0.020);
        assert_eq!(monitor.health().xruns, 1);

        // The dropout's details: the block started 29 ms after the expected 0.131 s, and the
        // callback came 50 ms late. Both count as one late callback, the catch-up callback not.
        let faults = monitor.health().faults;
        assert_eq!(faults.last_xrun_gap_us, 29_000);
        assert_eq!(faults.last_xrun_lateness_us, 50_000);
        assert_eq!(
            (faults.late_outputs, faults.last_late_output_us),
            (1, 50_000)
        );
    }

    /// A late callback whose block still plays on time (a deep device buffer absorbed it, as on a
    /// Bluetooth output) is no dropout.
    #[test]
    fn a_late_callback_without_a_gap_is_no_dropout() {
        let monitor = monitor();
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 2, Arc::clone(&monitor));
        let mut data = vec![0.0; 480 * 2];
        for k in 0..10 {
            let callback = k as f64 * 0.01;
            side.render(&mut data, callback, callback + 0.271);
        }
        let late = 0.09 + 0.06;
        side.render(&mut data, late, 0.09 + 0.271 + 0.01);
        assert_eq!(monitor.health().xruns, 0);
    }

    /// What a Bluetooth output reported at start: its position stalls while the link starts, so each
    /// playback timestamp lands a period later than the previous block predicts, for 220 ms.
    #[test]
    fn stalled_playback_timestamps_are_not_dropouts() {
        let monitor = monitor();
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 2, Arc::clone(&monitor));
        let mut whole = vec![0.0; 1056 * 2];
        side.render(&mut whole, 0.0, 0.0);
        let mut period = vec![0.0; 480 * 2];
        let mut buffered = 0.03;
        for k in 1..60 {
            let callback = k as f64 * 0.01;
            if k < 23 {
                buffered += 0.01;
            }
            side.render(&mut period, callback, callback + buffered);
        }
        assert_eq!(monitor.health().xruns, 0);
    }

    #[test]
    fn start_up_timestamps_are_not_dropouts() {
        let monitor = monitor();
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 2, Arc::clone(&monitor));
        let mut data = vec![0.0; 480 * 2];
        // What a Realtek output reported at start: playback timestamps settling over three callbacks.
        let mut big = vec![0.0; 1056 * 2];
        side.render(&mut big, 0.0, 0.0);
        side.render(&mut data, 0.005, 0.027);
        for k in 0..20 {
            let callback = 0.015 + k as f64 * 0.01;
            side.render(&mut data, callback, callback + 0.0316);
        }
        assert_eq!(monitor.health().xruns, 0);
        assert_eq!(monitor.latency().output_frames, 1517); // 31.6 ms
    }

    #[test]
    fn output_latency_is_the_time_from_callback_to_playback() {
        let monitor = monitor();
        let (_, process) = recording_process();
        let mut side = output_only(process, 2, 2, Arc::clone(&monitor));
        let mut data = vec![0.0; 480 * 2];
        for k in 0..10 {
            let callback = k as f64 * 0.01;
            side.render(&mut data, callback, callback + 0.025);
        }
        let latency = monitor.latency();
        assert_eq!(latency.output_frames, 1200); // 25 ms at 48 kHz
        assert_eq!(latency.input_frames, 0, "no input stream");
    }

    /// Both sides wired through a bridge, driven with fake timestamps like WASAPI would: input packets
    /// of 480 frames captured 6 ms before their callback, output blocks played 20 ms after theirs.
    /// A driver may flag a gap on one of the first input packets (a Studio 68c does on every start).
    /// Those packets are dropped unheard, so the gap is not a dropout; one after the warm-up is.
    #[test]
    fn input_gaps_count_as_dropouts_only_after_the_warm_up() {
        let monitor = monitor();
        let (bridge_in, _bridge_out) = bridge(
            &BridgeConfig {
                channels: 1,
                input_rate: RATE,
                output_rate: RATE,
                max_input_block: 480,
                max_output_block: 480,
            },
            Arc::clone(&monitor),
        )
        .unwrap();
        let mut input = InputSide::new(
            bridge_in,
            1,
            RATE,
            SharedSeconds::unknown(),
            Arc::clone(&monitor),
        );
        let packet = vec![0.0f32; 480];
        // cpal reports a packet's gap before handing over its data, so a gap reported while the
        // last warm-up packet is still to come belongs to a dropped packet.
        for k in 0..WARM_UP_CALLBACKS {
            monitor.record_input_xrun();
            let t = f64::from(k) * 0.01;
            input.capture(&packet, |s| s, t + 0.01, t);
        }
        assert_eq!(monitor.health().xruns, 0);

        monitor.record_input_xrun();
        assert_eq!(monitor.health().xruns, 1);
    }

    /// Input packets 10 ms apart are on time, give or take a millisecond of jitter; one that comes
    /// 15 ms after the previous one's end is counted late. The warm-up packets are not checked.
    #[test]
    fn late_input_packets_are_counted_with_their_lateness() {
        let monitor = monitor();
        let (bridge_in, _bridge_out) = bridge(
            &BridgeConfig {
                channels: 1,
                input_rate: RATE,
                output_rate: RATE,
                max_input_block: 480,
                max_output_block: 480,
            },
            Arc::clone(&monitor),
        )
        .unwrap();
        let mut input = InputSide::new(
            bridge_in,
            1,
            RATE,
            SharedSeconds::unknown(),
            Arc::clone(&monitor),
        );
        let packet = vec![0.0f32; 480];
        // A stalled warm-up packet, then steady packets with 1 ms of jitter.
        input.capture(&packet, |s| s, 0.0, 0.0);
        input.capture(&packet, |s| s, 0.5, 0.01);
        for k in 2..20 {
            let t = f64::from(k) * 0.01;
            let jitter = if k % 2 == 0 { 0.001 } else { 0.0 };
            input.capture(&packet, |s| s, 0.5 + t + jitter, t);
        }
        assert_eq!(monitor.health().faults.late_inputs, 0);

        // Due at 0.70 s (the previous packet's callback, 0.69 s, plus 10 ms); comes at 0.715 s.
        input.capture(&packet, |s| s, 0.5 + 0.215, 0.20);
        let faults = monitor.health().faults;
        assert_eq!((faults.late_inputs, faults.last_late_input_us), (1, 15_000));
    }

    #[test]
    fn input_reaches_the_process_and_round_trip_latency_adds_up() {
        let monitor = monitor();
        let (bridge_in, bridge_out) = bridge(
            &BridgeConfig {
                channels: 2,
                input_rate: RATE,
                output_rate: RATE,
                max_input_block: 480,
                max_output_block: 480,
            },
            Arc::clone(&monitor),
        )
        .unwrap();
        let shared = SharedSeconds::unknown();
        let mut input = InputSide::new(
            bridge_in,
            1,
            RATE,
            Arc::clone(&shared),
            Arc::clone(&monitor),
        );

        let peak = Arc::new(Mutex::new(0.0f32));
        let sink = Arc::clone(&peak);
        let process = move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
            let loudest = ins
                .iter()
                .flat_map(|ch| ch.iter())
                .fold(0.0f32, |m, s| m.max(s.abs()));
            let mut peak = sink.lock().unwrap();
            *peak = peak.max(loudest);
            outs[0].copy_from_slice(ins[0]);
        };
        let mut output = OutputSide::new(OutputSetup {
            process: Box::new(process),
            bridge: Some(bridge_out),
            input_channels: 2,
            output_channels: 2,
            device_channels: 2,
            rate: RATE,
            max_block: 480,
            input_device_latency: shared,
            monitor: Arc::clone(&monitor),
        });

        // A steady level of 0.5 from a mono 16-bit device.
        let packet = vec![16_384i16; 480];
        let mut device_buffer = vec![0.0; 480 * 2];
        for k in 0..300 {
            let t = k as f64 * 0.01;
            // The input callback runs 6 ms after its packet's first frame was captured.
            input.capture(&packet, |s| f32::from(s) / 32_768.0, t + 0.0101, t + 0.0041);
            output.render(&mut device_buffer, t + 0.0102, t + 0.0302);
        }

        assert!(*peak.lock().unwrap() > 0.45, "input reached the process");
        let health = monitor.health();
        assert_eq!(
            (health.ring_underruns, health.ring_overflows, health.xruns),
            (0, 0, 0)
        );
        let latency = monitor.latency();
        assert_eq!(
            latency.output_frames, 960,
            "20 ms from callback to playback"
        );
        // Input: 6 ms to the callback minus half a packet (the middle frame was captured 5 ms later
        // than the first), plus the time in the bridge.
        let device_frames: f64 = (0.006 - 479.0 / 2.0 / 48_000.0) * 48_000.0;
        let lower = device_frames.round() as u32;
        assert!(
            latency.input_frames > lower && latency.input_frames < lower + 2400,
            "input latency {} frames should be the device's {lower} plus under 50 ms of bridge",
            latency.input_frames
        );
    }

    /// Runs both sides through a bridge for six seconds of 10 ms blocks. `input_callback(k, capture)`
    /// gives the callback timestamp of input packet `k`, whose first frame was captured at `capture`.
    fn run_duplex(input_callback: impl Fn(usize, f64) -> f64) -> (Latency, crate::Health) {
        let monitor = monitor();
        let (bridge_in, bridge_out) = bridge(
            &BridgeConfig {
                channels: 2,
                input_rate: RATE,
                output_rate: RATE,
                max_input_block: 480,
                max_output_block: 480,
            },
            Arc::clone(&monitor),
        )
        .unwrap();
        let shared = SharedSeconds::unknown();
        let mut input = InputSide::new(
            bridge_in,
            2,
            RATE,
            Arc::clone(&shared),
            Arc::clone(&monitor),
        );
        let mut output = OutputSide::new(OutputSetup {
            process: Box::new(|_: &[&[f32]], _: &mut [&mut [f32]]| {}),
            bridge: Some(bridge_out),
            input_channels: 2,
            output_channels: 2,
            device_channels: 2,
            rate: RATE,
            max_block: 480,
            input_device_latency: shared,
            monitor: Arc::clone(&monitor),
        });
        let packet = vec![0.0f32; 480 * 2];
        let mut device_buffer = vec![0.0; 480 * 2];
        let start = 1000.0; // the performance counter is far from zero
        for k in 0..600 {
            let capture = start + k as f64 * 0.01;
            input.capture(&packet, |s| s, input_callback(k, capture), capture);
            let callback = capture + 0.0153;
            output.render(&mut device_buffer, callback, callback + 0.03);
        }
        (monitor.latency(), monitor.health())
    }

    /// What a WASAPI input reported on this project's test machine: the first packet's callback
    /// timestamp is 0, and later ones are the time the device clock was last read, which lags and
    /// alternates (about 19 ms, then 9 ms after the packet's first frame). Neither may bias the latency.
    #[test]
    fn input_start_up_and_stale_timestamps_do_not_bias_input_latency() {
        let (clean, clean_health) = run_duplex(|_, capture| capture + 0.0145);
        let (real, real_health) = run_duplex(|k, capture| match k {
            0 => 0.0,
            k if k % 2 == 1 => capture + 0.0195,
            _ => capture + 0.0095,
        });
        for health in [clean_health, real_health] {
            assert_eq!(
                (health.ring_underruns, health.ring_overflows, health.xruns),
                (0, 0, 0)
            );
        }
        // Device part: 14.5 ms to the callback minus 5 ms to the packet's middle frame, so about
        // 456 frames, plus the time in the bridge.
        assert!(
            clean.input_frames > 456 && clean.input_frames < 456 + 2400,
            "input latency {} frames",
            clean.input_frames
        );
        let difference = i64::from(real.input_frames) - i64::from(clean.input_frames);
        assert!(
            difference.abs() <= 48,
            "stale timestamps moved input latency by {difference} frames (clean {}, real {})",
            clean.input_frames,
            real.input_frames
        );
        assert_eq!(real.output_frames, clean.output_frames);
    }
}
