//! Devices, stream requests and what a backend agreed to.

use std::time::Duration;

/// A device's identifier, stable across restarts where the platform allows, so settings can remember
/// the user's choice. Opaque: compare it, store it as a string, but don't parse it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    /// Wraps an identifier, for example one read back from the config file.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The identifier as a string, for storing in the config file.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a device records or plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// A capture device (microphone, line in).
    Input,
    /// A playback device (speakers, headphones, line out).
    Output,
}

/// Which device to open for one direction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DeviceChoice {
    /// The system's default device for that direction.
    #[default]
    Default,
    /// A specific device from [`AudioBackend::devices`](crate::AudioBackend::devices).
    Id(DeviceId),
}

/// One device the user can pick, as listed by [`AudioBackend::devices`](crate::AudioBackend::devices).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// What to store to pick this device again.
    pub id: DeviceId,
    /// Human-readable name for the device list.
    pub name: String,
    /// Whether it records or plays.
    pub direction: Direction,
    /// Whether it is the system default for its direction.
    pub is_default: bool,
    /// Channels the device has in shared mode.
    pub channels: u16,
    /// Sample rates the device accepts, in Hz, lowest first.
    pub sample_rates: Vec<u32>,
}

/// What a node in an audio graph (the Linux backend's PipeWire node) links its ports to when it
/// starts. Backends that open devices themselves (WASAPI, the null and simulated backends) ignore it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Connect {
    /// Nothing: the user patches the ports in a patchbay.
    #[default]
    Nothing,
    /// Inputs from the default source (microphone, line in) and outputs to the default sink
    /// (speakers, headphones), channel by channel (left with left). A mono device feeds, or is fed
    /// by, every port.
    DefaultDevices,
    /// Each output port to the input port of the same channel on the same node: a cable inside the
    /// graph, for `tape-looper loopback-test`. The input then hears exactly what the output played,
    /// one graph cycle later (see [`StreamInfo::input_is_loopback`]).
    OwnOutputs,
}

/// What the app asks a backend to open.
///
/// The default asks for the system default devices, stereo in and out, at the output device's sample
/// rate and default period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamConfig {
    /// The input device. Ignored on Linux, where inputs are patched to the node's ports.
    pub input: DeviceChoice,
    /// The output device. Ignored on Linux, where outputs are patched to the node's ports.
    pub output: DeviceChoice,
    /// Input channels handed to [`Process`](crate::Process), 0 to [`MAX_CHANNELS`](crate::MAX_CHANNELS).
    pub input_channels: usize,
    /// Output channels handed to [`Process`](crate::Process), 1 to [`MAX_CHANNELS`](crate::MAX_CHANNELS).
    pub output_channels: usize,
    /// Sample rate in Hz, or `None` for the output device's own rate. On Linux, `None` follows the
    /// PipeWire graph's rate; a rate asks the graph for it, and the stream fails to start if the graph
    /// runs at another one.
    pub sample_rate: Option<u32>,
    /// Device period in frames, or `None` for the device default. On Linux, the quantum the node asks
    /// the PipeWire graph for (default 256 frames); the graph may still run shorter cycles if another
    /// node asks for them.
    pub period_frames: Option<u32>,
    /// How much audio the output device's buffer holds (Windows only; other backends ignore it).
    /// `None` means 20 ms, or `period_frames` if that is longer: two of the usual 10 ms shared-mode
    /// periods, so a callback that Windows wakes a few milliseconds late is not a dropout. WASAPI still
    /// calls back once per device period, so blocks stay the same size; a deeper buffer lets a callback
    /// come later without the device running dry, at the cost of as much output latency (which the
    /// measured latency includes). Overrides `period_frames` for the output on Windows, where cpal
    /// passes either one to WASAPI as the buffer size.
    pub output_buffer: Option<Duration>,
    /// What to link the node's ports to at start (Linux only; other backends ignore it).
    pub connect: Connect,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            input: DeviceChoice::Default,
            output: DeviceChoice::Default,
            input_channels: 2,
            output_channels: 2,
            sample_rate: None,
            period_frames: None,
            output_buffer: None,
            connect: Connect::Nothing,
        }
    }
}

/// What a backend agreed to when it started. Fixed for the life of the stream.
///
/// [`AudioBackend::start`](crate::AudioBackend::start) passes this to the app's `build` closure so the
/// engine can be allocated at the right size before audio starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    /// The sample rate [`Process`](crate::Process) runs at, in Hz. On Windows this is the output
    /// device's rate; input from a device at another rate is resampled to it.
    pub sample_rate: u32,
    /// The longest block [`Process`](crate::Process) is ever called with, in frames.
    pub max_block_frames: usize,
    /// Input channels handed to [`Process`](crate::Process), as asked for.
    pub input_channels: usize,
    /// Output channels handed to [`Process`](crate::Process), as asked for.
    pub output_channels: usize,
    /// Name of the input device that was opened.
    pub input_device: String,
    /// Name of the output device that was opened.
    pub output_device: String,
    /// Whether the input is a copy of the output made inside the OS's audio system rather than sound
    /// from outside: a loopback capture of an output device on Windows (which hears that output as
    /// Windows mixes it), or on Linux the node's outputs linked to its own inputs
    /// ([`Connect::OwnOutputs`], which hears them one graph cycle later). A round trip measured through
    /// it never passes the device's converters, and nothing reports its delay, so a latency trim
    /// measured that way does not apply to recording.
    pub input_is_loopback: bool,
}
