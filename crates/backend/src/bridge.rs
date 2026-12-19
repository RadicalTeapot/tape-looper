//! The two-clock bridge: joins an input device and an output device that run on separate clocks.
//!
//! On Windows the input and output are separate WASAPI streams with separate callbacks. Even when they
//! nominally run at the same rate, their crystals differ by tens of ppm, so input arrives slightly faster
//! or slower than the output consumes it. Left alone, a ring between them slowly fills up or runs dry.
//!
//! ```text
//! input callback ── push ──► [ ring ] ── pull ──► resampler ──► Process inputs (output callback)
//!                                 │                    ▲
//!                                 └── fill ──► controller (ratio)
//! ```
//!
//! - The input callback [pushes](BridgeInput::push) samples into a lock-free ring (`rtrb`).
//! - The output callback [pulls](BridgeOutput::pull) exactly the frames the engine needs. They come out
//!   of a sinc resampler (`rubato`), which also converts between different nominal rates (44.1 kHz in,
//!   48 kHz out).
//! - A controller keeps the ring at a target fill and steers the resampler's ratio with a
//!   proportional-integral loop. In steady state the integral term equals the clock drift, which is
//!   reported in [`Health::drift_ppm`](crate::Health::drift_ppm).
//! - Input arrives in blocks, so the raw fill seen at a pull jumps by a whole block depending on when
//!   the last push landed. Both callbacks pass a timestamp on one shared clock; the controller adds the
//!   input that has accrued since the last push, which turns the jumpy fill into a smooth one. Without
//!   this, the measured fill drifts by up to half a block as the two callbacks slide past each other,
//!   which skews the latency estimate by up to 5 ms.
//! - The resampler is always on, even for one device on one clock: the ratio then settles at 1.0.
//!
//! Neither side allocates, locks or blocks. Ring underruns and overflows are counted in the stream's
//! [`Health`](crate::Health); after an underrun the bridge re-primes the ring to its target before
//! playing input again.

#[cfg(test)]
mod tests;

use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, fence};

use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::{InterleavedSlice, SequentialSlice};
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, Resizable, SincInterpolationParameters,
    WindowFunction,
};

use crate::BackendError;
use crate::process::{MAX_CHANNELS, Planar};
use crate::stream::Monitor;

/// Sinc filter length: about 64 frames (1.3 ms at 48 kHz) of delay, flat to about 20 kHz.
const SINC_LEN: usize = 128;
/// The most the controller may speed up or slow down input, as a fraction (0.5% = 5000 ppm). Real
/// clocks differ by tens of ppm; the headroom lets the loop recover quickly from a disturbance.
const MAX_CORRECTION: f64 = 0.005;
/// Time constant of the low-pass on the measured fill, in seconds. Smooths out the sawtooth that the
/// two block sizes make in the fill.
const FILL_FILTER_SECONDS: f64 = 0.5;
/// Natural period of the control loop, in seconds. Slow enough that ratio changes are inaudible, fast
/// enough to settle well within a minute.
const LOOP_PERIOD_SECONDS: f64 = 30.0;
/// Extra cushion in the ring beyond the worst-case block sizes, in seconds: how late an input packet
/// may come without the ring running dry. A Studio 68c on Windows delivers the odd packet 13 to 15 ms
/// late (seen in 30-minute soaks); 2 ms left the ring 70 to 190 frames short each time. The cushion
/// adds as much to the input latency, which the measured latency includes, so overdubs still land
/// in place.
const MARGIN_SECONDS: f64 = 0.015;
/// How long priming watches the callbacks' phase before input starts playing, in seconds. See
/// [`BridgeOutput::prime`].
const PRIME_SECONDS: f64 = 0.2;

/// Proportional gain, per second, for a critically damped loop.
const KP: f64 = 2.0 * TAU / LOOP_PERIOD_SECONDS;
/// Integral gain, per second squared.
const KI: f64 = (TAU / LOOP_PERIOD_SECONDS) * (TAU / LOOP_PERIOD_SECONDS);

/// What the bridge joins.
#[derive(Clone, Debug)]
pub(crate) struct BridgeConfig {
    /// Channels carried through the bridge (what the engine asked for).
    pub(crate) channels: usize,
    /// The input device's nominal rate, in Hz.
    pub(crate) input_rate: u32,
    /// The output device's nominal rate, in Hz. The engine runs at this rate.
    pub(crate) output_rate: u32,
    /// The largest block the input callback delivers, in frames.
    pub(crate) max_input_block: usize,
    /// The largest block [`BridgeOutput::pull`] is asked for, in frames.
    pub(crate) max_output_block: usize,
}

/// Creates a bridge: the input half goes to the input callback, the output half to the output callback.
/// Allocates everything it will ever need, so call it before audio starts.
pub(crate) fn bridge(
    config: &BridgeConfig,
    monitor: Arc<Monitor>,
) -> Result<(BridgeInput, BridgeOutput), BackendError> {
    let BridgeConfig {
        channels,
        input_rate,
        output_rate,
        max_input_block,
        max_output_block,
    } = *config;
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(BackendError::Unsupported(format!(
            "{channels} bridged channels (1 to {MAX_CHANNELS})"
        )));
    }
    if input_rate == 0 || output_rate == 0 || max_input_block == 0 || max_output_block == 0 {
        return Err(BackendError::Unsupported(format!(
            "bridge from {max_input_block} frames at {input_rate} Hz \
             to {max_output_block} frames at {output_rate} Hz"
        )));
    }

    let nominal_ratio = f64::from(output_rate) / f64::from(input_rate);
    let resampler = Async::<f32>::new_sinc(
        nominal_ratio,
        1.0 + 2.0 * MAX_CORRECTION,
        &SincInterpolationParameters::new(SINC_LEN, WindowFunction::BlackmanHarris2),
        max_output_block,
        channels,
        FixedAsync::Output,
    )
    .map_err(|e| BackendError::Unsupported(format!("drift resampler: {e}")))?;

    // At a pull, the ring must still hold one pull's worth of input even when the next input block is
    // a full block away. Aim for that plus a margin; the ring itself holds several times more.
    let max_pull = resampler.input_frames_max();
    let margin = (MARGIN_SECONDS * f64::from(input_rate)).ceil() as usize;
    let target_fill = max_input_block + max_pull + margin;
    let capacity = 4 * target_fill + max_input_block;
    let (producer, consumer) = RingBuffer::<f32>::new(capacity * channels);
    let log = Arc::new(PushLog::default());

    let input = BridgeInput {
        producer,
        channels,
        log: Arc::clone(&log),
        frames_pushed: 0,
        pushes: 0,
        monitor: Arc::clone(&monitor),
    };
    let output = BridgeOutput {
        consumer,
        resampler,
        scratch: vec![0.0; max_pull * channels],
        channels,
        input_rate: f64::from(input_rate),
        output_rate: f64::from(output_rate),
        max_input_block,
        max_output_block,
        target_fill,
        resync_above: 3 * target_fill,
        log,
        last_push: PushSnapshot::default(),
        frames_consumed: 0,
        priming: true,
        prime: PrimeStats::default(),
        filtered_fill: target_fill as f64,
        integral: 0.0,
        monitor,
    };
    Ok((input, output))
}

/// The input callback's half of the bridge.
pub(crate) struct BridgeInput {
    producer: Producer<f32>,
    channels: usize,
    log: Arc<PushLog>,
    /// Frames written into the ring so far.
    frames_pushed: u64,
    /// Pushes that wrote at least one frame.
    pushes: u64,
    monitor: Arc<Monitor>,
}

impl BridgeInput {
    /// Pushes one input block, interleaved with `device_channels` channels per frame. `now` is the
    /// callback's time in seconds, on the same clock as [`BridgeOutput::pull`]'s.
    ///
    /// Device channels map to bridge channels one to one. A mono device feeds every bridge channel;
    /// bridge channels the device lacks get silence; extra device channels are ignored. If the ring is
    /// full, the frames that don't fit are dropped and an overflow is counted.
    pub(crate) fn push(&mut self, interleaved: &[f32], device_channels: usize, now: f64) {
        if device_channels == 0 {
            return;
        }
        let frames = interleaved.len() / device_channels;
        let room = self.producer.slots() / self.channels;
        let fits = frames.min(room);
        if fits < frames {
            self.monitor.record_ring_overflow();
        }
        if fits == 0 {
            return;
        }
        let channels = self.channels;
        let Ok(chunk) = self.producer.write_chunk_uninit(fits * channels) else {
            return;
        };
        chunk.fill_from_iter((0..fits * channels).map(|i| {
            let (frame, channel) = (i / channels, i % channels);
            if channel < device_channels {
                interleaved[frame * device_channels + channel]
            } else if device_channels == 1 {
                interleaved[frame]
            } else {
                0.0
            }
        }));

        self.frames_pushed += fits as u64;
        self.pushes += 1;
        self.log.write(PushSnapshot {
            time: now,
            frames: self.frames_pushed,
            pushes: self.pushes,
        });
    }
}

/// The output callback's half of the bridge.
pub(crate) struct BridgeOutput {
    consumer: Consumer<f32>,
    resampler: Async<f32>,
    /// One pull's worth of interleaved input, copied out of the ring.
    scratch: Vec<f32>,
    channels: usize,
    input_rate: f64,
    output_rate: f64,
    max_input_block: usize,
    max_output_block: usize,
    /// The smoothed fill, in input frames, the controller aims for.
    target_fill: usize,
    /// Above this many frames in the ring (after an overflow, or a stalled output), drop the excess at
    /// once.
    resync_above: usize,
    log: Arc<PushLog>,
    /// The latest consistent read of the push log.
    last_push: PushSnapshot,
    /// Frames read or dropped from the ring so far.
    frames_consumed: u64,
    /// Waiting for the ring to reach its target before playing input.
    priming: bool,
    /// What priming has learned so far.
    prime: PrimeStats,
    /// Low-passed smoothed fill, in input frames.
    filtered_fill: f64,
    /// Integral of the fill error, in seconds × seconds. `KI * integral` is the drift estimate.
    integral: f64,
    monitor: Arc<Monitor>,
}

impl BridgeOutput {
    /// Fills the first `frames` frames of every channel of `out` with input, resampled to the output
    /// clock. `frames` must be between 1 and the configured `max_output_block`, and `out` must have
    /// the bridge's channel count. `now` is the callback's time in seconds, on the same clock as
    /// [`BridgeInput::push`]'s.
    ///
    /// Plays silence while the ring is priming. If the ring holds too little input, counts an
    /// underrun, plays silence and re-primes.
    pub(crate) fn pull(&mut self, out: &mut Planar, frames: usize, now: f64) {
        debug_assert!(frames >= 1 && frames <= self.max_output_block);
        debug_assert!(out.channels() == self.channels && frames <= out.capacity());

        let mut available = self.available();
        if self.priming {
            if !self.prime(&mut available, frames, now) {
                out.silence(frames);
                self.publish(available);
                return;
            }
            self.priming = false;
            // The integral (the drift estimate) carries over a re-prime: the clocks haven't changed.
            self.resampler.reset();
        } else if available > self.resync_above {
            self.trim_to_target(&mut available, now);
        }

        self.steer(now, frames);

        // The ratio is within bounds and `frames` within the chunk size by construction, so these
        // cannot fail; if they somehow did, the previous settings would stay, which is harmless.
        let _ = self.resampler.set_chunk_size(frames);
        let needed = self.resampler.input_frames_next();
        if available < needed {
            // `steer` has just refreshed `last_push`.
            let input_age = if self.last_push.pushes == 0 {
                0.0
            } else {
                now - self.last_push.time
            };
            self.monitor
                .record_ring_underrun(needed - available, input_age);
            self.priming = true;
            self.prime = PrimeStats::default();
            out.silence(frames);
            self.publish(available);
            return;
        }

        let samples = needed * self.channels;
        if let Ok(chunk) = self.consumer.read_chunk(samples) {
            let (first, second) = chunk.as_slices();
            self.scratch[..first.len()].copy_from_slice(first);
            self.scratch[first.len()..samples].copy_from_slice(second);
            chunk.commit_all();
            self.frames_consumed += needed as u64;
        }

        let capacity = out.capacity();
        let resampled = match (
            InterleavedSlice::new(&self.scratch[..samples], self.channels, needed),
            SequentialSlice::new_mut(out.samples_mut(), self.channels, capacity),
        ) {
            (Ok(input), Ok(mut output)) => self
                .resampler
                .process_into_buffer(&input, &mut output, None)
                .is_ok_and(|(_, produced)| produced == frames),
            _ => false,
        };
        if !resampled {
            out.silence(frames);
        }
        self.publish(available - needed);
    }

    /// Average delay from a sample being pushed to it reaching the engine, in output frames: the time it
    /// waits in the ring plus the resampler's filter delay. Add the input device's own latency (from
    /// capture to the push) to get the full input latency.
    pub(crate) fn latency_frames(&self) -> f64 {
        self.filtered_fill / self.input_rate * self.output_rate
            + self.resampler.output_delay() as f64
    }

    /// The controller's current estimate of how much faster the input clock runs than the output
    /// clock, in ppm.
    pub(crate) fn drift_ppm(&self) -> f64 {
        KI * self.integral * 1e6
    }

    /// The smoothed fill, in input frames, the controller aims for.
    #[cfg(test)]
    pub(crate) fn target_fill(&self) -> usize {
        self.target_fill
    }

    /// Input frames waiting in the ring.
    fn available(&self) -> usize {
        self.consumer.slots() / self.channels
    }

    /// One pull while priming; returns `true` when input should start playing, with the ring trimmed so
    /// the smoothed fill (what the controller steers) starts at the target.
    ///
    /// The smoothed fill differs from the ring's raw fill by where the pull falls between two pushes
    /// (up to half an input block either way) plus that moment's callback jitter. Trimming the raw fill
    /// to the target left the controller up to half a block off; trimming on one smoothed reading left
    /// it off by one reading's jitter. Either way it then spent about ten seconds pulling the fill in,
    /// moving the input latency by as much and winding the drift estimate up by tens to hundreds of
    /// ppm on the way.
    ///
    /// So once the ring holds a block more than the target, priming spends [`PRIME_SECONDS`] consuming
    /// input at the nominal rate, as playing would, which holds the smoothed fill steady, and averages
    /// it (read before each pull's consumption, as the controller reads it), which averages the jitter
    /// out. Then it drops the average's excess over the target and input starts playing.
    fn prime(&mut self, available: &mut usize, frames: usize, now: f64) -> bool {
        if !self.prime.holding {
            let hold = self.target_fill + self.max_input_block;
            if *available < hold {
                return false;
            }
            self.skip(*available - hold);
            *available = hold;
            self.prime.holding = true;
        }
        self.prime.fill_sum += self.smoothed_fill(now);
        self.prime.pulls += 1;
        self.prime.seconds += frames as f64 / self.output_rate;

        if self.prime.seconds < PRIME_SECONDS {
            // Consume what this pull would have, so the fill stays where it is being measured.
            self.prime.owed += frames as f64 * self.input_rate / self.output_rate;
            let take = (self.prime.owed.floor() as usize).min(*available);
            self.skip(take);
            *available -= take;
            self.prime.owed -= take as f64;
            return false;
        }

        let average = self.prime.fill_sum / f64::from(self.prime.pulls);
        let max_pull = self.scratch.len() / self.channels;
        let excess = (average - self.target_fill as f64).round().max(0.0) as usize;
        let excess = excess.min(available.saturating_sub(max_pull));
        self.skip(excess);
        *available -= excess;
        self.prime = PrimeStats::default();
        self.filtered_fill = average - excess as f64;
        true
    }

    /// Drops input so the smoothed fill (what the controller steers) is at the target, and restarts
    /// the controller's fill filter there: the quick resync after the ring has piled up (an overflow
    /// or a stalled output), where one reading is close enough. Never leaves less than one pull in the
    /// ring.
    fn trim_to_target(&mut self, available: &mut usize, now: f64) {
        let fill = self.smoothed_fill(now);
        let max_pull = self.scratch.len() / self.channels;
        let excess = (fill - self.target_fill as f64).round().max(0.0) as usize;
        let excess = excess.min(available.saturating_sub(max_pull));
        self.skip(excess);
        *available -= excess;
        self.filtered_fill = self.smoothed_fill(now);
    }

    /// Drops `frames` input frames from the ring.
    fn skip(&mut self, frames: usize) {
        if let Ok(chunk) = self.consumer.read_chunk(frames * self.channels) {
            chunk.commit_all();
            self.frames_consumed += frames as u64;
        }
    }

    /// The fill as if input arrived continuously instead of in blocks, in input frames: what the last
    /// push left in the ring, plus the input that has accrued since, minus half a block. Averaged over
    /// time, this equals the ring's actual fill.
    fn smoothed_fill(&mut self, now: f64) -> f64 {
        if let Some(snapshot) = self.log.read() {
            self.last_push = snapshot;
        }
        let PushSnapshot {
            time,
            frames,
            pushes,
        } = self.last_push;
        if pushes == 0 {
            return self.available() as f64;
        }
        let average_block = frames as f64 / pushes as f64;
        // Capped so a stalled input can't make the ring look full.
        let accrued =
            ((now - time) * self.input_rate).clamp(0.0, 2.0 * self.max_input_block as f64);
        frames as f64 - self.frames_consumed as f64 + accrued - average_block / 2.0
    }

    /// Updates the controller with the fill at this pull and sets the resampler's ratio for it.
    fn steer(&mut self, now: f64, frames: usize) {
        let fill = self.smoothed_fill(now);
        let dt = frames as f64 / self.output_rate;
        let smoothing = (dt / FILL_FILTER_SECONDS).min(1.0);
        self.filtered_fill += smoothing * (fill - self.filtered_fill);

        // Error in seconds of input; positive when input is piling up.
        let error = (self.filtered_fill - self.target_fill as f64) / self.input_rate;
        let integral_limit = MAX_CORRECTION / KI;
        self.integral = (self.integral + error * dt).clamp(-integral_limit, integral_limit);
        let correction = (KP * error + KI * self.integral).clamp(-MAX_CORRECTION, MAX_CORRECTION);

        // Consuming input faster means fewer output frames per input frame: a lower ratio.
        let _ = self
            .resampler
            .set_resample_ratio_relative(1.0 / (1.0 + correction), true);
    }

    fn publish(&self, fill: usize) {
        self.monitor.set_ring_status(fill, self.drift_ppm());
    }
}

/// What priming has seen since the ring first held enough input.
#[derive(Clone, Copy, Debug, Default)]
struct PrimeStats {
    /// The ring has reached a block over the target and is being held there.
    holding: bool,
    /// Sum of the smoothed fill over the pulls since, in input frames.
    fill_sum: f64,
    pulls: u32,
    /// Output time those pulls covered.
    seconds: f64,
    /// Input frames owed to the nominal consumption, carried between pulls.
    owed: f64,
}

/// What the input side last reported: when it pushed, and running totals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PushSnapshot {
    /// Time of the latest push, in seconds.
    time: f64,
    /// Frames written into the ring so far.
    frames: u64,
    /// Pushes so far.
    pushes: u64,
}

/// A single-writer sequence lock over a [`PushSnapshot`]: the input side writes it after every push,
/// the output side reads a consistent copy without ever waiting.
#[derive(Default)]
struct PushLog {
    /// Odd while a write is in progress.
    sequence: AtomicU64,
    time_bits: AtomicU64,
    frames: AtomicU64,
    pushes: AtomicU64,
}

impl PushLog {
    /// Publishes a snapshot. Only the input side calls this.
    fn write(&self, snapshot: PushSnapshot) {
        let sequence = self.sequence.load(Ordering::Relaxed);
        self.sequence.store(sequence + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.time_bits
            .store(snapshot.time.to_bits(), Ordering::Relaxed);
        self.frames.store(snapshot.frames, Ordering::Relaxed);
        self.pushes.store(snapshot.pushes, Ordering::Relaxed);
        self.sequence.store(sequence + 2, Ordering::Release);
    }

    /// Reads a consistent snapshot, or `None` if a write kept getting in the way (then the caller keeps
    /// its previous one). Never blocks.
    fn read(&self) -> Option<PushSnapshot> {
        for _ in 0..4 {
            let before = self.sequence.load(Ordering::Acquire);
            if before % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let snapshot = PushSnapshot {
                time: f64::from_bits(self.time_bits.load(Ordering::Relaxed)),
                frames: self.frames.load(Ordering::Relaxed),
                pushes: self.pushes.load(Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if self.sequence.load(Ordering::Relaxed) == before {
                return Some(snapshot);
            }
        }
        None
    }
}
