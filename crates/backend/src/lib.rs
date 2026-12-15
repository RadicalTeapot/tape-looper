//! Audio I/O for each platform, behind one interface.
//!
//! The backend opens the audio devices, runs the audio thread and calls a process callback with planar
//! input and output buffers once per block. It knows nothing about tracks or tapes: the app hands it a
//! [`Process`] that runs the engine.
//!
//! # How the app uses it
//!
//! 1. List devices with [`AudioBackend::devices`] and let the user pick.
//! 2. Call [`AudioBackend::start`] with a [`StreamConfig`] and a `build` closure. The backend opens the
//!    devices, agrees a sample rate and block size, and calls `build` once with the resulting
//!    [`StreamInfo`], off the audio thread, so the engine can be allocated at the right size. Then audio
//!    starts and the returned [`Process`] is called once per block.
//! 3. Keep the [`RunningStream`]. Read [`RunningStream::latency`] to place overdubs and
//!    [`RunningStream::health`] for the readout. Drop it to stop audio.
//!
//! # Backends
//!
//! - [`NullBackend`]: no hardware. A timer thread calls the callback at real-time pace with silent
//!   input. Runs on every OS; used for running without a device and for tests.
//! - [`SimBackend`]: no hardware either, but two simulated devices on separate clocks (drift, different
//!   rates, callback jitter) joined by a simulated cable from the output back to the input, with
//!   injectable stalls. Their callbacks run the same per-callback code and two-clock bridge as the
//!   WASAPI backend, so drift correction, dropout detection and latency measurement can be tested on
//!   every OS without a virtual cable driver.
//! - `WasapiBackend` (Windows only): WASAPI shared mode through `cpal`, with the input and output
//!   devices chosen by the user. They are separate streams with separate callbacks, joined by the
//!   two-clock bridge: a lock-free ring plus an always-on sinc resampler whose ratio is steered by how
//!   full the ring is. That absorbs the drift between the two devices' clocks and any difference in
//!   their nominal rates. The app's [`Process`] runs on the output device's thread. Dropouts are
//!   counted from WASAPI's capture discontinuity flag (input) and from gaps in the playback timestamps
//!   (output). Latency is measured from the callbacks' timestamps plus the time spent in the bridge.
//!   Every output is also listed as an input, `<name> (loopback)`, which captures what that output
//!   plays: a cable-free way to run the app's checks on real WASAPI streams
//!   ([`StreamInfo::input_is_loopback`]).
//! - `PipeWireBackend` (Linux only): the app is one duplex PipeWire node, "Tape Looper", built on
//!   `pw_filter` through `pipewire-sys` (the only unsafe code in the crate). Its input and output
//!   ports (`in_L`, `in_R`, `out_L`, `out_R`) are processed in one callback on PipeWire's real-time
//!   data thread, on the graph's clock, so there is no drift to correct and no bridge. There are no
//!   devices to pick: the ports are patched in a patchbay or with `pw-link`. The node asks for a
//!   256-frame quantum and follows the graph's sample rate; the engine is built once the graph first
//!   runs the node and reports its rate. Latency is what PipeWire reports for whatever is patched to
//!   the ports. Xruns are counted from missed cycle deadlines and from time the driver reports lost.
//!
//! Platform-only types are named without links here, because each OS's documentation leaves the
//! other's out.
//!
//! See `docs/SPEC.md`, "Audio I/O".

// The two-clock bridge and the per-callback duplex code are pure Rust. The WASAPI backend runs them on
// real devices and the simulated backend on simulated ones, so they are built on every OS.
mod bridge;
mod duplex;
mod null;
#[cfg(target_os = "linux")]
mod pipewire;
mod process;
mod sim;
mod stream;
mod types;
#[cfg(windows)]
mod wasapi;

pub use null::NullBackend;
#[cfg(target_os = "linux")]
pub use pipewire::{DEFAULT_NODE_NAME, DEFAULT_QUANTUM, PipeWireBackend};
pub use process::{MAX_CHANNELS, Process};
pub use sim::{SimBackend, SimDevice, Stall};
pub use stream::{Faults, Health, LATE_CALLBACK_US, Latency, RunningStream, StreamState};
pub use types::{Connect, DeviceChoice, DeviceId, DeviceInfo, Direction, StreamConfig, StreamInfo};
#[cfg(windows)]
pub use wasapi::WasapiBackend;

use std::fmt;

// Unit tests run under a global allocator that can forbid allocation, to prove the audio-thread paths
// never allocate.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

/// The closure the app passes to [`AudioBackend::start`]: given what the backend agreed, it builds the
/// [`Process`] that will run on the audio thread. Called once, before audio starts, so it may allocate.
pub type BuildProcess<'a> = Box<dyn FnOnce(&StreamInfo) -> Box<dyn Process> + 'a>;

/// One audio system: WASAPI on Windows, PipeWire on Linux, or [`NullBackend`] or [`SimBackend`]
/// anywhere.
pub trait AudioBackend {
    /// Input and output devices the user can pick. Empty on Linux, where the app is one PipeWire node
    /// and its ports are patched in the PipeWire graph instead.
    fn devices(&self) -> Result<Vec<DeviceInfo>, BackendError>;

    /// Opens the devices, agrees a sample rate and block size, calls `build` once with what was agreed,
    /// then starts audio and calls the returned [`Process`] once per block on the audio thread.
    ///
    /// `build` runs on the calling thread before audio starts, so it may allocate.
    fn start(
        &self,
        config: &StreamConfig,
        build: BuildProcess<'_>,
    ) -> Result<RunningStream, BackendError>;
}

/// Why a backend could not list devices or start a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// The chosen device is not there (unplugged, or a stale ID from the config file).
    DeviceNotFound(DeviceId),
    /// The device or backend cannot do what was asked (channel count, sample rate, period).
    Unsupported(String),
    /// The operating system's audio service reported an error.
    Device(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceNotFound(id) => write!(f, "audio device not found: {}", id.as_str()),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::Device(message) => write!(f, "audio device error: {message}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// Checks the channel counts every backend has to honour.
fn check_channels(config: &StreamConfig) -> Result<(), BackendError> {
    if config.input_channels > MAX_CHANNELS {
        return Err(BackendError::Unsupported(format!(
            "{} input channels (at most {MAX_CHANNELS})",
            config.input_channels
        )));
    }
    if config.output_channels == 0 || config.output_channels > MAX_CHANNELS {
        return Err(BackendError::Unsupported(format!(
            "{} output channels (1 to {MAX_CHANNELS})",
            config.output_channels
        )));
    }
    Ok(())
}
