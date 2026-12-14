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
}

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
}

impl Monitor {
    /// A monitor for a stream whose nominal block lasts `budget`.
    pub(crate) fn new(budget: Duration) -> Self {
        let monitor = Self::default();
        monitor.budget_us.store(micros(budget), Ordering::Relaxed);
        monitor
    }

    /// Sets the time one nominal block lasts, once the block size is known.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set_budget(&self, budget: Duration) {
        self.budget_us.store(micros(budget), Ordering::Relaxed);
    }

    /// Flags a lost device.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set_device_lost(&self, direction: Direction) {
        let code = match direction {
            Direction::Input => 1,
            Direction::Output => 2,
        };
        self.state.store(code, Ordering::Relaxed);
    }

    /// Counts one process call that took `elapsed`.
    pub(crate) fn record_callback(&self, elapsed: Duration) {
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.worst_callback_us
            .fetch_max(micros(elapsed), Ordering::Relaxed);
    }

    /// Counts one dropout.
    pub(crate) fn record_xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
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
            self.record_xrun();
        }
    }

    /// Counts one time the output side found too little input in the ring.
    pub(crate) fn record_ring_underrun(&self) {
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
        }
    }
}

fn micros(duration: Duration) -> u32 {
    u32::try_from(duration.as_micros()).unwrap_or(u32::MAX)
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
