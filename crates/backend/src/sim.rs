//! [`SimBackend`]: a simulated pair of audio devices on separate clocks, joined by a simulated cable,
//! run through the same two-clock path as the WASAPI backend.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::bridge::{BridgeConfig, bridge};
use crate::duplex::{InputSide, OutputSetup, OutputSide, SharedSeconds};
use crate::stream::Monitor;
use crate::{
    AudioBackend, BackendError, BuildProcess, DeviceChoice, DeviceId, DeviceInfo, Direction,
    RunningStream, StreamConfig, StreamInfo, check_channels,
};

const INPUT_ID: &str = "sim-input";
const OUTPUT_ID: &str = "sim-output";
const INPUT_NAME: &str = "Simulated input";
const OUTPUT_NAME: &str = "Simulated output";

/// Each simulated device's own latency beyond its period, in seconds: the output plays a buffer one
/// period plus this after its callback is due, and an input packet arrives this long after its last
/// frame was captured.
const DEVICE_DELAY_SECONDS: f64 = 0.001;
/// Simulated time of the stream's start. Not zero, like a real clock that has been running.
const START_SECONDS: f64 = 1.0;
/// How much of the output the cable remembers, in seconds beyond its delay.
const CABLE_HISTORY_SECONDS: f64 = 1.0;
/// The longest cable delay [`SimBackend::with_cable_delay`] accepts.
const MAX_CABLE_DELAY: Duration = Duration::from_secs(2);

/// One simulated device's nominal sample rate and callback period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimDevice {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Frames per callback.
    pub period_frames: u32,
}

/// A stalled device callback, injected to check that dropouts are caught.
///
/// An output stall longer than about a period makes the output device play silence: the backend
/// counts an xrun. An input stall holds the input packets back and then delivers them all at once, so
/// the bridge's ring runs dry if the stall is longer than its cushion: the backend counts ring
/// underruns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall {
    /// Which device's callbacks stall.
    pub direction: Direction,
    /// When the stall starts, from the start of the stream.
    pub at: Duration,
    /// How long no callback runs.
    pub length: Duration,
}

/// A simulated input and output device on separate clocks, joined by a cable from the output back to
/// the input.
///
/// It stands in for two devices such as two USB interfaces: each has its own sample rate, period and
/// clock, their callbacks wake up late by a random jitter, and the cable carries what the output plays
/// back to the input after a set delay. Faults can be injected: a [`Stall`]ed input or output callback
/// at a chosen time.
///
/// Only the devices are simulated. Their callbacks run the WASAPI backend's own per-callback code,
/// joined by the same two-clock bridge, so drift correction, dropout detection and latency measurement
/// behave as they do on Windows. Unlike a virtual cable driver, every run is the same, and it runs on
/// every OS inside `cargo test`.
///
/// Lists one input (`sim-input`) and one output (`sim-output`), both defaults. Defaults: both devices
/// at 48 kHz with a 480-frame period, no drift, 1 ms of callback jitter, and a cable with no delay of
/// its own, so the measured round trip matches the reported latency.
///
/// Input channel *n* hears output channel *n* through the cable (the last output channel if there are
/// fewer outputs). [`StreamConfig::sample_rate`] overrides the output device's rate (the input keeps
/// its own, as on WASAPI), and [`StreamConfig::period_frames`] overrides both devices' periods.
///
/// # Timing
///
/// One thread plays both devices on one simulated timeline, in time order, paced to the wall clock so
/// the app sees audio run in real time. The timestamps handed to the callbacks come from the timeline,
/// not from the wall clock, so a busy machine that makes the thread late does not count as a dropout:
/// only injected stalls do. A process call that takes longer than its block is not a dropout here
/// either; [`Health::worst_callback_us`](crate::Health::worst_callback_us) shows that.
///
/// - The output clock is the reference. The output device plays a buffer one period plus 1 ms after
///   its callback is due.
/// - The input clock runs [`with_drift_ppm`](Self::with_drift_ppm) fast (or slow). Each input packet is
///   delivered 1 ms after its last frame was captured.
/// - Every callback wakes up late by a random 0 to [`with_jitter_ms`](Self::with_jitter_ms), from a
///   seeded generator.
/// - The [cable delay](Self::with_cable_delay) shows in no timestamp, like the converter and driver
///   latency that the config file's trim corrects on real hardware.
#[derive(Clone, Debug)]
pub struct SimBackend {
    input: SimDevice,
    output: SimDevice,
    drift_ppm: f64,
    jitter_ms: f64,
    cable: Option<Duration>,
    stalls: Vec<Stall>,
    seed: u64,
}

impl SimBackend {
    /// Two devices at 48 kHz with 480-frame periods on matching clocks, 1 ms of jitter, and a cable
    /// with no delay of its own.
    pub fn new() -> Self {
        let device = SimDevice {
            sample_rate: 48_000,
            period_frames: 480,
        };
        Self {
            input: device,
            output: device,
            drift_ppm: 0.0,
            jitter_ms: 1.0,
            cable: Some(Duration::ZERO),
            stalls: Vec::new(),
            seed: 0x5EED_CAB1E,
        }
    }

    /// Sets the input device's rate and period.
    pub fn with_input(mut self, device: SimDevice) -> Self {
        self.input = device;
        self
    }

    /// Sets the output device's rate and period. The engine runs at the output's rate.
    pub fn with_output(mut self, device: SimDevice) -> Self {
        self.output = device;
        self
    }

    /// Makes the input clock run this many parts per million faster than the output clock (slower if
    /// negative). Real devices differ by tens of ppm; the bridge corrects up to 5000.
    pub fn with_drift_ppm(mut self, ppm: f64) -> Self {
        self.drift_ppm = if ppm.is_finite() { ppm } else { 0.0 };
        self
    }

    /// Makes every callback wake up late by a random 0 to `ms` milliseconds. Keep it under 2 ms: dropout
    /// detection allows for 2 ms of callback jitter, so more can hide an injected output stall.
    pub fn with_jitter_ms(mut self, ms: f64) -> Self {
        self.jitter_ms = if ms.is_finite() { ms.max(0.0) } else { 0.0 };
        self
    }

    /// Gives the cable a delay of its own, up to 2 s, that no timestamp shows: like the converter
    /// latency of a real interface, it makes overdubs land that much late until the trim corrects it.
    pub fn with_cable_delay(mut self, delay: Duration) -> Self {
        self.cable = Some(delay.min(MAX_CABLE_DELAY));
        self
    }

    /// Unplugs the cable: the input hears silence.
    pub fn without_cable(mut self) -> Self {
        self.cable = None;
        self
    }

    /// Adds a stalled callback. See [`Stall`].
    pub fn with_stall(mut self, stall: Stall) -> Self {
        self.stalls.push(stall);
        self
    }

    /// Seeds the jitter, so a run can be repeated exactly or varied.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }
}

impl Default for SimBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for SimBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        let device = |id: &str, name: &str, direction, rate| {
            let mut sample_rates = vec![44_100, 48_000, 96_000];
            if !sample_rates.contains(&rate) {
                sample_rates.push(rate);
                sample_rates.sort_unstable();
            }
            DeviceInfo {
                id: DeviceId::new(id),
                name: name.to_owned(),
                direction,
                is_default: true,
                channels: 2,
                sample_rates,
            }
        };
        Ok(vec![
            device(
                INPUT_ID,
                INPUT_NAME,
                Direction::Input,
                self.input.sample_rate,
            ),
            device(
                OUTPUT_ID,
                OUTPUT_NAME,
                Direction::Output,
                self.output.sample_rate,
            ),
        ])
    }

    fn start(
        &self,
        config: &StreamConfig,
        build: BuildProcess<'_>,
    ) -> Result<RunningStream, BackendError> {
        check_channels(config)?;
        check_device(&config.input, INPUT_ID)?;
        check_device(&config.output, OUTPUT_ID)?;
        let output = SimDevice {
            sample_rate: config.sample_rate.unwrap_or(self.output.sample_rate),
            period_frames: config.period_frames.unwrap_or(self.output.period_frames),
        };
        let input = SimDevice {
            period_frames: config.period_frames.unwrap_or(self.input.period_frames),
            ..self.input
        };
        for device in [input, output] {
            if device.sample_rate == 0 || device.period_frames == 0 {
                return Err(BackendError::Unsupported(format!(
                    "sample rate {} Hz with a {}-frame period",
                    device.sample_rate, device.period_frames
                )));
            }
        }
        let out_period = output.period_frames as usize;
        let info = StreamInfo {
            sample_rate: output.sample_rate,
            max_block_frames: out_period,
            input_channels: config.input_channels,
            output_channels: config.output_channels,
            input_device: if config.input_channels > 0 {
                INPUT_NAME.to_owned()
            } else {
                String::new()
            },
            output_device: OUTPUT_NAME.to_owned(),
            input_is_loopback: false,
        };
        let monitor = Arc::new(Monitor::new(Duration::from_secs_f64(
            out_period as f64 / f64::from(output.sample_rate),
        )));
        let input_latency = SharedSeconds::unknown();

        let (bridge_output, input_device) = if config.input_channels > 0 {
            let (bridge_in, bridge_out) = bridge(
                &BridgeConfig {
                    channels: config.input_channels,
                    input_rate: input.sample_rate,
                    output_rate: output.sample_rate,
                    max_input_block: input.period_frames as usize,
                    max_output_block: out_period,
                },
                Arc::clone(&monitor),
            )?;
            let side = InputSide::new(
                bridge_in,
                config.input_channels,
                input.sample_rate,
                Arc::clone(&input_latency),
                Arc::clone(&monitor),
            );
            let true_rate = f64::from(input.sample_rate) * (1.0 + self.drift_ppm * 1e-6);
            (
                Some(bridge_out),
                Some(InputDevice::new(
                    side,
                    input,
                    config.input_channels,
                    true_rate,
                )),
            )
        } else {
            (None, None)
        };

        let process = build(&info);
        let side = OutputSide::new(OutputSetup {
            process,
            bridge: bridge_output,
            input_channels: config.input_channels,
            output_channels: config.output_channels,
            device_channels: config.output_channels,
            rate: output.sample_rate,
            max_block: out_period,
            input_device_latency: input_latency,
            monitor: Arc::clone(&monitor),
        });
        let output_device = OutputDevice::new(side, output, config.output_channels);
        let cable = match (&input_device, self.cable) {
            (Some(_), Some(delay)) => Some(Cable::new(
                config.output_channels,
                output.sample_rate,
                delay.as_secs_f64(),
            )),
            _ => None,
        };
        let stalls = |direction| -> Vec<(f64, f64)> {
            self.stalls
                .iter()
                .filter(|stall| stall.direction == direction)
                .map(|stall| {
                    let from = START_SECONDS + stall.at.as_secs_f64();
                    (from, from + stall.length.as_secs_f64())
                })
                .collect()
        };
        let devices = Devices {
            input: input_device,
            output: output_device,
            cable,
            rng: Rng(self.seed | 1),
            jitter: self.jitter_ms * 1e-3,
            input_stalls: stalls(Direction::Input),
            output_stalls: stalls(Direction::Output),
            monitor: Arc::clone(&monitor),
        };

        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("sim-audio".to_owned())
                .spawn(move || run(devices, &stop))
                .map_err(|e| {
                    BackendError::Device(format!("could not start the audio thread: {e}"))
                })?
        };
        Ok(RunningStream::new(
            info,
            monitor,
            Box::new(SimStream {
                stop,
                thread: Some(thread),
            }),
        ))
    }
}

fn check_device(choice: &DeviceChoice, known: &str) -> Result<(), BackendError> {
    match choice {
        DeviceChoice::Id(id) if id.as_str() != known => {
            Err(BackendError::DeviceNotFound(id.clone()))
        }
        _ => Ok(()),
    }
}

/// The simulated output device. Its clock is the reference: device frame `f` plays at
/// `START_SECONDS + f / rate`.
struct OutputDevice {
    side: OutputSide,
    rate: f64,
    period: usize,
    channels: usize,
    /// The interleaved device buffer, allocated once.
    buffer: Vec<f32>,
    /// The device frame the next buffer starts at.
    next_frame: u64,
    /// When the next callback is due, before jitter.
    due: f64,
    /// When the next callback runs: `due` plus jitter, or the end of a stall.
    next_callback: f64,
    /// From a callback being due to its buffer playing.
    latency: f64,
}

impl OutputDevice {
    fn new(side: OutputSide, device: SimDevice, channels: usize) -> Self {
        let rate = f64::from(device.sample_rate);
        let period = device.period_frames as usize;
        let latency = period as f64 / rate + DEVICE_DELAY_SECONDS;
        let due = START_SECONDS - latency;
        Self {
            side,
            rate,
            period,
            channels,
            buffer: vec![0.0; period * channels],
            next_frame: 0,
            due,
            next_callback: due,
            latency,
        }
    }

    fn play_time(&self, frame: u64) -> f64 {
        START_SECONDS + frame as f64 / self.rate
    }
}

/// The simulated input device. Its clock runs at `true_rate`: device frame `g` is captured at
/// `START_SECONDS + g / true_rate`.
struct InputDevice {
    side: InputSide,
    true_rate: f64,
    period: usize,
    channels: usize,
    /// The interleaved packet, allocated once.
    buffer: Vec<f32>,
    /// The device frame the next packet starts at.
    next_frame: u64,
    /// When the next callback runs: due plus jitter, or the end of a stall.
    next_callback: f64,
}

impl InputDevice {
    fn new(side: InputSide, device: SimDevice, channels: usize, true_rate: f64) -> Self {
        let period = device.period_frames as usize;
        let mut input = Self {
            side,
            true_rate,
            period,
            channels,
            buffer: vec![0.0; period * channels],
            next_frame: 0,
            next_callback: 0.0,
        };
        input.next_callback = input.due();
        input
    }

    fn capture_time(&self, frame: u64) -> f64 {
        START_SECONDS + frame as f64 / self.true_rate
    }

    /// When the next packet's callback is due: its last frame captured, plus the device delay.
    fn due(&self) -> f64 {
        self.capture_time(self.next_frame + self.period as u64) + DEVICE_DELAY_SECONDS
    }
}

/// The cable: a history of what the output device played, by device frame, read back at any time.
struct Cable {
    /// Channel after channel, each `len` frames, written circularly by device frame.
    history: Vec<f32>,
    len: usize,
    rate: f64,
    delay: f64,
    /// One past the last device frame written; frames before `written - len` are forgotten.
    written: u64,
}

impl Cable {
    fn new(channels: usize, rate: u32, delay: f64) -> Self {
        let len = ((delay + CABLE_HISTORY_SECONDS) * f64::from(rate)).ceil() as usize + 1;
        Self {
            history: vec![0.0; channels * len],
            len,
            rate: f64::from(rate),
            delay,
            written: 0,
        }
    }

    /// Stores a buffer that starts playing at device frame `start`; frames skipped since the last
    /// buffer (a dropout) are silence.
    fn store(&mut self, start: u64, interleaved: &[f32], channels: usize) {
        let frames = interleaved.len() / channels;
        let silent_from = self.written.max(start.saturating_sub(self.len as u64));
        for frame in silent_from..start {
            let at = (frame % self.len as u64) as usize;
            for channel in 0..channels {
                self.history[channel * self.len + at] = 0.0;
            }
        }
        for (i, samples) in interleaved.chunks_exact(channels).enumerate() {
            let at = ((start + i as u64) % self.len as u64) as usize;
            for (channel, &sample) in samples.iter().enumerate() {
                self.history[channel * self.len + at] = sample;
            }
        }
        self.written = start + frames as u64;
    }

    /// What arrives at the input end at `time` on output `channel` (the nearest frame played one cable
    /// delay earlier), or silence if that was never played or is forgotten.
    fn at(&self, time: f64, channel: usize) -> f32 {
        let frame = ((time - self.delay - START_SECONDS) * self.rate).round();
        if frame < 0.0 {
            return 0.0;
        }
        let frame = frame as u64;
        if frame >= self.written || frame + (self.len as u64) < self.written {
            return 0.0;
        }
        self.history[channel * self.len + (frame % self.len as u64) as usize]
    }
}

/// Everything the simulation thread owns.
struct Devices {
    input: Option<InputDevice>,
    output: OutputDevice,
    cable: Option<Cable>,
    rng: Rng,
    /// Largest jitter in seconds.
    jitter: f64,
    /// Stall windows in simulated seconds, from and to.
    input_stalls: Vec<(f64, f64)>,
    output_stalls: Vec<(f64, f64)>,
    monitor: Arc<Monitor>,
}

impl Devices {
    /// When a callback due at `due` runs: late by the jitter, and not before the end of a stall it
    /// falls in.
    fn wake(&mut self, due: f64, stalls_of: Direction) -> f64 {
        let time = due + self.rng.unit() * self.jitter;
        let stalls = match stalls_of {
            Direction::Input => &self.input_stalls,
            Direction::Output => &self.output_stalls,
        };
        stalls
            .iter()
            .find(|&&(from, to)| time >= from && time < to)
            .map_or(time, |&(_, to)| to)
    }

    /// Runs the output callback that is due.
    fn render(&mut self) {
        let started = Instant::now();
        let output = &mut self.output;
        let callback = output.next_callback;
        // A buffer delivered too late to play on time plays one device latency after its callback,
        // and the device plays silence until then.
        let mut start = output.next_frame;
        if callback + DEVICE_DELAY_SECONDS > output.play_time(start) {
            let late_start = (callback + output.latency - START_SECONDS) * output.rate;
            start = start.max(late_start.ceil() as u64);
        }
        output.buffer.fill(0.0);
        let playback = output.play_time(start);
        output.side.render(&mut output.buffer, callback, playback);
        if let Some(cable) = &mut self.cable {
            cable.store(start, &output.buffer, output.channels);
        }
        output.next_frame = start + output.period as u64;
        output.due = output.play_time(output.next_frame) - output.latency;
        self.monitor.record_callback(started.elapsed());
        let due = self.output.due;
        self.output.next_callback = self.wake(due, Direction::Output);
    }

    /// Runs the input callback that is due.
    fn capture(&mut self) {
        let Some(input) = &mut self.input else {
            return;
        };
        let callback = input.next_callback;
        let first = input.next_frame;
        for (i, samples) in input.buffer.chunks_exact_mut(input.channels).enumerate() {
            let time = START_SECONDS + (first + i as u64) as f64 / input.true_rate;
            for (channel, sample) in samples.iter_mut().enumerate() {
                *sample = self.cable.as_ref().map_or(0.0, |cable| {
                    let last = cable.history.len() / cable.len - 1;
                    cable.at(time, channel.min(last))
                });
            }
        }
        let capture = input.capture_time(first);
        input.side.capture(&input.buffer, |s| s, callback, capture);
        input.next_frame += input.period as u64;
        let due = input.due();
        let next = self.wake(due, Direction::Input);
        if let Some(input) = &mut self.input {
            input.next_callback = next;
        }
    }
}

/// The simulation thread: runs the device callbacks in time order, each when the wall clock reaches
/// its simulated time.
fn run(mut devices: Devices, stop: &AtomicBool) {
    let origin = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let input_next = devices
            .input
            .as_ref()
            .map_or(f64::INFINITY, |input| input.next_callback);
        let output_next = devices.output.next_callback;
        let time = input_next.min(output_next);
        let wall = origin + Duration::from_secs_f64((time - START_SECONDS).max(0.0));
        let now = Instant::now();
        if wall > now {
            thread::sleep(wall - now);
        }
        if input_next <= output_next {
            devices.capture();
        } else {
            devices.render();
        }
    }
}

/// A small deterministic random generator (xorshift64*).
struct Rng(u64);

impl Rng {
    /// A number in `0.0..1.0`.
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Keeps the simulation thread alive; dropping it stops and joins the thread.
struct SimStream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SimStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            // A panic in the process callback has already been reported on that thread.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
