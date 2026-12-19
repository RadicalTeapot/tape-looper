//! A running stream, and what it reports while it runs: latency and health.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use crate::{Direction, StreamInfo};

/// Round-trip latency in frames at the stream's sample rate, measured while audio runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Latency {
    /// From sound reaching the input to it reaching [`Process`](crate::Process): device latency, plus
    /// the ring cushion and resampler delay on Windows.
    pub input_frames: u32,
    /// From [`Process`](crate::Process) writing a sample to it leaving the output.
    pub output_frames: u32,
}

impl Latency {
    /// Input plus output latency: how far behind the playhead an overdub has to be written.
    pub fn round_trip_frames(&self) -> u32 {
        self.input_frames + self.output_frames
    }
}

/// Whether a stream is still connected to its devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    /// Audio is flowing.
    Running,
    /// A device disappeared (for example, a USB interface was unplugged). If it was the output, audio
    /// has stopped; if it was the input, audio runs on with silent inputs. Start a new stream to
    /// recover.
    DeviceLost(Direction),
}

/// A snapshot of a stream's health, for the UI readout and the soak test. Reading it never blocks the
/// audio thread.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Health {
    /// Whether the devices are still there.
    pub state: StreamState,
    /// Process calls so far.
    pub callbacks: u64,
    /// Blocks the device played or captured late (an audible dropout), detected from gaps in the
    /// device's timestamps.
    pub xruns: u64,
    /// Times the output side needed input the ring did not have yet (Windows, two-device bridge).
    pub ring_underruns: u64,
    /// Times the input side found the ring full and had to drop input (Windows, two-device bridge).
    pub ring_overflows: u64,
    /// Input frames waiting in the ring right now (Windows, two-device bridge).
    pub ring_fill_frames: u32,
    /// How far the input clock runs from the output clock, in parts per million, as the drift
    /// correction currently estimates it.
    pub drift_ppm: f64,
    /// The slowest process call so far, in microseconds.
    pub worst_callback_us: u32,
    /// The time one nominal block lasts, in microseconds: a process call must take less than this.
    pub budget_us: u32,
    /// Counts and details of individual faults, to tell their causes apart.
    pub faults: Faults,
}

/// Running counts of fault events, each with the details of the latest one, for diagnosing dropouts
/// (the soak test prints a line whenever one of the counts moves). Times are in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    /// Gaps the input driver flagged (Windows). These are also counted in [`Health::xruns`].
    pub input_xruns: u64,
    /// Output dropouts detected from the device's timestamps (a late callback left a gap). These are
    /// also counted in [`Health::xruns`]; the rest of that count are gaps a driver flagged.
    pub output_xruns: u64,
    /// For the latest output dropout: how much later than the previous block's end the block started
    /// playing.
    pub last_xrun_gap_us: u32,
    /// For the latest output dropout: how much later than one period after the previous callback the
    /// callback came.
    pub last_xrun_lateness_us: u32,
    /// Output callbacks that came more than [`LATE_CALLBACK_US`] later than one period after the
    /// previous one, whether or not a dropout followed.
    pub late_outputs: u64,
    /// How late the latest late output callback was.
    pub last_late_output_us: u32,
    /// Input packets that came more than [`LATE_CALLBACK_US`] later than the previous packet's length
    /// after it (Windows, two-device bridge).
    pub late_inputs: u64,
    /// How late the latest late input packet was.
    pub last_late_input_us: u32,
    /// For the latest ring underrun: how many input frames the pull was short.
    pub last_underrun_short_frames: u32,
    /// For the latest ring underrun: how long before the pull the latest input packet had arrived.
    pub last_underrun_input_age_us: u32,
    /// Process calls that took longer than the budget.
    pub slow_callbacks: u64,
    /// How long the latest slow process call took.
    pub last_slow_callback_us: u32,
}

/// A device callback this much later than its nominal time counts in [`Faults::late_outputs`] or
/// [`Faults::late_inputs`], in microseconds.
pub const LATE_CALLBACK_US: u32 = 3_000;

/// Audio runs while this exists. Dropping it stops audio and releases the devices.
///
/// It stays on the thread that started it (device handles on some platforms cannot move between
/// threads), so it is neither `Send` nor `Sync`.
pub struct RunningStream {
    // Declared first so the device handles drop before anything else.
    _devices: Box<dyn Any>,
    info: StreamInfo,
    monitor: Arc<Monitor>,
}

impl RunningStream {
    /// Wraps a started stream. `devices` owns whatever keeps audio running; dropping it must stop audio.
    pub(crate) fn new(info: StreamInfo, monitor: Arc<Monitor>, devices: Box<dyn Any>) -> Self {
        Self {
            _devices: devices,
            info,
            monitor,
        }
    }

    /// What was agreed when the stream started.
    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    /// The latest measured latency. Settles about a second after start.
    pub fn latency(&self) -> Latency {
        self.monitor.latency()
    }

    /// The latest health counters.
    pub fn health(&self) -> Health {
        self.monitor.health()
    }
}

/// Counters shared between the audio threads (writers) and [`RunningStream`] (reader). Every field is
/// an atomic, so writing never locks or allocates.
#[derive(Default)]
pub(crate) struct Monitor {
    /// 0 = running, 1 = input lost, 2 = output lost.
    state: AtomicU8,
    callbacks: AtomicU64,
    xruns: AtomicU64,
    /// Set once the input side has dropped its warm-up packets.
    input_started: AtomicBool,
    ring_underruns: AtomicU64,
    ring_overflows: AtomicU64,
    ring_fill_frames: AtomicU32,
    drift_ppm_bits: AtomicU64,
    worst_callback_us: AtomicU32,
    budget_us: AtomicU32,
    input_latency_frames: AtomicU32,
    output_latency_frames: AtomicU32,
    input_xruns: AtomicU64,
    output_xruns: AtomicU64,
    last_xrun_gap_us: AtomicU32,
    last_xrun_lateness_us: AtomicU32,
    late_outputs: AtomicU64,
    last_late_output_us: AtomicU32,
    late_inputs: AtomicU64,
    last_late_input_us: AtomicU32,
    last_underrun_short_frames: AtomicU32,
    last_underrun_input_age_us: AtomicU32,
    slow_callbacks: AtomicU64,
    last_slow_callback_us: AtomicU32,
}

impl Monitor {
    /// A monitor for a stream whose nominal block lasts `budget`.
    pub(crate) fn new(budget: Duration) -> Self {
        let monitor = Self::default();
        monitor.budget_us.store(micros(budget), Ordering::Relaxed);
        monitor
    }

    /// Sets the time one nominal block lasts, once the block size is known.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    pub(crate) fn set_budget(&self, budget: Duration) {
        self.budget_us.store(micros(budget), Ordering::Relaxed);
    }

    /// Flags a lost device.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    pub(crate) fn set_device_lost(&self, direction: Direction) {
        let code = match direction {
            Direction::Input => 1,
            Direction::Output => 2,
        };
        self.state.store(code, Ordering::Relaxed);
    }

    /// Counts one process call that took `elapsed`.
    /// A call over the budget is also counted as slow.
    pub(crate) fn record_callback(&self, elapsed: Duration) {
        let us = micros(elapsed);
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.worst_callback_us.fetch_max(us, Ordering::Relaxed);
        let budget = self.budget_us.load(Ordering::Relaxed);
        if budget > 0 && us > budget {
            self.last_slow_callback_us.store(us, Ordering::Relaxed);
            self.slow_callbacks.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Counts one dropout.
    pub(crate) fn record_xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one output dropout that a late callback caused: the block played `gap` seconds after
    /// the previous one ended, and the callback came `lateness` seconds late.
    pub(crate) fn record_output_xrun(&self, gap: f64, lateness: f64) {
        self.last_xrun_gap_us
            .store(seconds_to_micros(gap), Ordering::Relaxed);
        self.last_xrun_lateness_us
            .store(seconds_to_micros(lateness), Ordering::Relaxed);
        self.output_xruns.fetch_add(1, Ordering::Relaxed);
        self.record_xrun();
    }

    /// Counts one output callback that came `lateness` seconds late.
    pub(crate) fn record_late_output(&self, lateness: f64) {
        self.last_late_output_us
            .store(seconds_to_micros(lateness), Ordering::Relaxed);
        self.late_outputs.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one input packet that came `lateness` seconds late.
    pub(crate) fn record_late_input(&self, lateness: f64) {
        self.last_late_input_us
            .store(seconds_to_micros(lateness), Ordering::Relaxed);
        self.late_inputs.fetch_add(1, Ordering::Relaxed);
    }

    /// Notes that the input side has finished its warm-up and is feeding the bridge.
    pub(crate) fn mark_input_started(&self) {
        self.input_started.store(true, Ordering::Release);
    }

    /// Counts a gap the input driver reported, unless the input side is still warming up. Drivers
    /// may flag a discontinuity on one of the first packets after the stream starts (a PreSonus
    /// Studio 68c does every time). Those packets are dropped unheard, so the gap loses nothing.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn record_input_xrun(&self) {
        if self.input_started.load(Ordering::Acquire) {
            self.input_xruns.fetch_add(1, Ordering::Relaxed);
            self.record_xrun();
        }
    }

    /// Counts one time the output side found too little input in the ring: it was `short_frames`
    /// short, and the latest input packet had arrived `input_age` seconds before.
    pub(crate) fn record_ring_underrun(&self, short_frames: usize, input_age: f64) {
        self.last_underrun_short_frames.store(
            u32::try_from(short_frames).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );
        self.last_underrun_input_age_us
            .store(seconds_to_micros(input_age), Ordering::Relaxed);
        self.ring_underruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one time the input side found the ring full.
    pub(crate) fn record_ring_overflow(&self) {
        self.ring_overflows.fetch_add(1, Ordering::Relaxed);
    }

    /// Publishes the ring's fill and the current drift estimate.
    pub(crate) fn set_ring_status(&self, fill_frames: usize, drift_ppm: f64) {
        self.ring_fill_frames.store(
            u32::try_from(fill_frames).unwrap_or(u32::MAX),
            Ordering::Relaxed,
        );
        self.drift_ppm_bits
            .store(drift_ppm.to_bits(), Ordering::Relaxed);
    }

    /// Publishes a new latency measurement.
    pub(crate) fn set_latency(&self, latency: Latency) {
        self.input_latency_frames
            .store(latency.input_frames, Ordering::Relaxed);
        self.output_latency_frames
            .store(latency.output_frames, Ordering::Relaxed);
    }

    pub(crate) fn latency(&self) -> Latency {
        Latency {
            input_frames: self.input_latency_frames.load(Ordering::Relaxed),
            output_frames: self.output_latency_frames.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn health(&self) -> Health {
        let state = match self.state.load(Ordering::Relaxed) {
            1 => StreamState::DeviceLost(Direction::Input),
            2 => StreamState::DeviceLost(Direction::Output),
            _ => StreamState::Running,
        };
        Health {
            state,
            callbacks: self.callbacks.load(Ordering::Relaxed),
            xruns: self.xruns.load(Ordering::Relaxed),
            ring_underruns: self.ring_underruns.load(Ordering::Relaxed),
            ring_overflows: self.ring_overflows.load(Ordering::Relaxed),
            ring_fill_frames: self.ring_fill_frames.load(Ordering::Relaxed),
            drift_ppm: f64::from_bits(self.drift_ppm_bits.load(Ordering::Relaxed)),
            worst_callback_us: self.worst_callback_us.load(Ordering::Relaxed),
            budget_us: self.budget_us.load(Ordering::Relaxed),
            faults: Faults {
                input_xruns: self.input_xruns.load(Ordering::Relaxed),
                output_xruns: self.output_xruns.load(Ordering::Relaxed),
                last_xrun_gap_us: self.last_xrun_gap_us.load(Ordering::Relaxed),
                last_xrun_lateness_us: self.last_xrun_lateness_us.load(Ordering::Relaxed),
                late_outputs: self.late_outputs.load(Ordering::Relaxed),
                last_late_output_us: self.last_late_output_us.load(Ordering::Relaxed),
                late_inputs: self.late_inputs.load(Ordering::Relaxed),
                last_late_input_us: self.last_late_input_us.load(Ordering::Relaxed),
                last_underrun_short_frames: self.last_underrun_short_frames.load(Ordering::Relaxed),
                last_underrun_input_age_us: self.last_underrun_input_age_us.load(Ordering::Relaxed),
                slow_callbacks: self.slow_callbacks.load(Ordering::Relaxed),
                last_slow_callback_us: self.last_slow_callback_us.load(Ordering::Relaxed),
            },
        }
    }
}

fn micros(duration: Duration) -> u32 {
    u32::try_from(duration.as_micros()).unwrap_or(u32::MAX)
}

/// Seconds to whole microseconds, clamped to `0..=u32::MAX`.
fn seconds_to_micros(seconds: f64) -> u32 {
    (seconds * 1e6).round().clamp(0.0, f64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_monitor_reports_a_healthy_stream() {
        let monitor = Monitor::new(Duration::from_millis(10));
        let health = monitor.health();
        assert_eq!(health.state, StreamState::Running);
        assert_eq!(health.callbacks, 0);
        assert_eq!(health.drift_ppm, 0.0);
        assert_eq!(health.budget_us, 10_000);
    }

    #[test]
    fn monitor_keeps_the_worst_callback_time() {
        let monitor = Monitor::new(Duration::from_millis(10));
        monitor.record_callback(Duration::from_micros(300));
        monitor.record_callback(Duration::from_micros(900));
        monitor.record_callback(Duration::from_micros(100));
        let health = monitor.health();
        assert_eq!(health.callbacks, 3);
        assert_eq!(health.worst_callback_us, 900);
        assert_eq!(health.faults.slow_callbacks, 0);
    }

    #[test]
    fn monitor_counts_slow_callbacks_and_keeps_the_latest() {
        let monitor = Monitor::new(Duration::from_millis(10));
        monitor.record_callback(Duration::from_millis(12));
        monitor.record_callback(Duration::from_millis(3));
        monitor.record_callback(Duration::from_millis(16));
        let faults = monitor.health().faults;
        assert_eq!(faults.slow_callbacks, 2);
        assert_eq!(faults.last_slow_callback_us, 16_000);
    }

    #[test]
    fn monitor_keeps_the_details_of_the_latest_fault() {
        let monitor = Monitor::new(Duration::from_millis(10));
        monitor.record_output_xrun(0.010, 0.0125);
        monitor.record_ring_underrun(112, 0.0213);
        monitor.record_late_input(0.0114);
        monitor.record_late_output(0.004);
        let health = monitor.health();
        assert_eq!((health.xruns, health.faults.output_xruns), (1, 1));
        assert_eq!(health.ring_underruns, 1);
        let faults = health.faults;
        assert_eq!(
            (faults.last_xrun_gap_us, faults.last_xrun_lateness_us),
            (10_000, 12_500)
        );
        assert_eq!(faults.last_underrun_short_frames, 112);
        assert_eq!(faults.last_underrun_input_age_us, 21_300);
        assert_eq!((faults.late_inputs, faults.last_late_input_us), (1, 11_400));
        assert_eq!(
            (faults.late_outputs, faults.last_late_output_us),
            (1, 4_000)
        );
    }

    #[test]
    fn input_driver_gaps_count_only_after_the_warm_up() {
        let monitor = Monitor::new(Duration::from_millis(10));
        monitor.record_input_xrun();
        assert_eq!(monitor.health().faults.input_xruns, 0);
        monitor.mark_input_started();
        monitor.record_input_xrun();
        let health = monitor.health();
        assert_eq!((health.xruns, health.faults.input_xruns), (1, 1));
    }

    #[test]
    fn round_trip_is_input_plus_output() {
        let latency = Latency {
            input_frames: 300,
            output_frames: 500,
        };
        assert_eq!(latency.round_trip_frames(), 800);
    }
}
