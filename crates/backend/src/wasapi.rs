//! The Windows backend: WASAPI shared mode through `cpal`.
//!
//! The input and output devices are separate WASAPI streams with their own callbacks and their own
//! clocks. They are joined by the [bridge](crate::bridge), and the [duplex](crate::duplex) code does the
//! work inside each callback. The app's [`Process`] runs on the output stream's thread.
//!
//! Shared mode runs every stream at its device's mix format: the output at the requested sample rate (or
//! the device's own), the input at the input device's own rate and channel count. The bridge converts
//! between the two rates.
//!
//! Every output device is also listed as an input, `<name> (loopback)`: WASAPI loopback capture of
//! what that output plays. With the same device as the output it needs no cable, real or virtual, and
//! runs on the output's own clock. It hears the output as Windows mixes it, not through the device's
//! converters, so it checks overdub placement through real WASAPI streams but cannot calibrate the
//! latency trim; [`StreamInfo::input_is_loopback`] says when it is in use.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, FromSample, SampleFormat, SizedSample, StreamInstant};
use rtrb::RingBuffer;

use crate::bridge::{BridgeConfig, bridge};
use crate::duplex::{InputSide, OutputSetup, OutputSide, SharedSeconds};
use crate::stream::Monitor;
use crate::{
    AudioBackend, BackendError, BuildProcess, DeviceChoice, DeviceId, DeviceInfo, Direction,
    RunningStream, StreamConfig, StreamInfo, check_channels,
};

/// Sample rates offered in device lists, when the device accepts them.
const STANDARD_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// How long to wait for WASAPI to set up a stream.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Starts the ID of a loopback input: the output device's own ID follows.
const LOOPBACK_PREFIX: &str = "loopback:";
/// How much audio the output buffer holds when [`StreamConfig::output_buffer`] is `None`: two of the
/// usual 10 ms shared-mode periods. With a single period, any callback that Windows wakes late is a
/// dropout, and 2 to 3 ms driver stalls (Wi-Fi, ACPI) caused 2 to 20 of them in 30-minute soaks on a
/// laptop; at 20 ms the same laptop soaked clean, riding out a callback 7 ms late.
const DEFAULT_OUTPUT_BUFFER: Duration = Duration::from_millis(20);

/// WASAPI shared mode on Windows, through `cpal`.
///
/// Devices are listed and remembered by their WASAPI endpoint ID. Input and output may be the same
/// interface or two different ones; either way they run as two streams joined by a drift-correcting
/// bridge, so the [`Health`](crate::Health) drift and ring figures apply to both cases.
///
/// Each output device is listed a second time as an input named `<name> (loopback)`, which captures
/// what that output plays (WASAPI loopback capture). Never a default.
pub struct WasapiBackend {
    host: cpal::Host,
}

impl WasapiBackend {
    /// Connects to WASAPI.
    pub fn new() -> Result<Self, BackendError> {
        let host = cpal::host_from_id(cpal::HostId::Wasapi).map_err(device_error)?;
        Ok(Self { host })
    }

    fn find(
        &self,
        choice: &DeviceChoice,
        direction: Direction,
    ) -> Result<cpal::Device, BackendError> {
        match choice {
            DeviceChoice::Default => {
                let device = match direction {
                    Direction::Input => self.host.default_input_device(),
                    Direction::Output => self.host.default_output_device(),
                };
                device.ok_or_else(|| {
                    BackendError::Device(format!("no default {} device", direction_name(direction)))
                })
            }
            DeviceChoice::Id(id) => cpal::DeviceId::from_str(id.as_str())
                .ok()
                .and_then(|cpal_id| self.host.device_by_id(&cpal_id))
                .ok_or_else(|| BackendError::DeviceNotFound(id.clone())),
        }
    }

    /// The input device to open, and whether it is an output captured in loopback.
    fn find_input(&self, choice: &DeviceChoice) -> Result<(cpal::Device, bool), BackendError> {
        if let DeviceChoice::Id(id) = choice
            && let Some(output_id) = id.as_str().strip_prefix(LOOPBACK_PREFIX)
        {
            let output = DeviceChoice::Id(DeviceId::new(output_id));
            let device = self
                .find(&output, Direction::Output)
                .map_err(|_| BackendError::DeviceNotFound(id.clone()))?;
            return Ok((device, true));
        }
        Ok((self.find(choice, Direction::Input)?, false))
    }
}

impl AudioBackend for WasapiBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        let default_id = |device: Option<cpal::Device>| device.and_then(|d| d.id().ok());
        let default_input = default_id(self.host.default_input_device());
        let default_output = default_id(self.host.default_output_device());

        let mut list = Vec::new();
        for (direction, devices, default) in [
            (Direction::Input, self.host.input_devices(), &default_input),
            (
                Direction::Output,
                self.host.output_devices(),
                &default_output,
            ),
        ] {
            for device in devices.map_err(device_error)? {
                // A device that vanishes while listing is simply left out.
                if let Some(info) = describe(&device, direction, default.as_ref()) {
                    list.push(info);
                }
            }
        }
        for device in self.host.output_devices().map_err(device_error)? {
            if let Some(output) = describe(&device, Direction::Output, None) {
                list.push(DeviceInfo {
                    id: DeviceId::new(format!("{LOOPBACK_PREFIX}{}", output.id.as_str())),
                    name: format!("{} (loopback)", output.name),
                    direction: Direction::Input,
                    ..output
                });
            }
        }
        Ok(list)
    }

    fn start(
        &self,
        config: &StreamConfig,
        build: BuildProcess<'_>,
    ) -> Result<RunningStream, BackendError> {
        check_channels(config)?;
        let buffer_size = config
            .period_frames
            .map_or(BufferSize::Default, BufferSize::Fixed);

        let output_device = self.find(&config.output, Direction::Output)?;
        let output_format = output_device
            .default_output_config()
            .map_err(device_error)?;
        let output_rate = config.sample_rate.unwrap_or(output_format.sample_rate());
        let output_config = cpal::StreamConfig {
            channels: output_format.channels(),
            sample_rate: output_rate,
            buffer_size: output_buffer_size(config, output_rate),
        };
        let output_name = output_device.to_string();

        let input_device = if config.input_channels > 0 {
            Some(self.find_input(&config.input)?)
        } else {
            None
        };

        // The callbacks need state that can only be built once both streams exist (their periods size
        // the bridge, and the app's `build` needs the output period). It is handed over through
        // one-slot queues before the streams are started.
        let monitor = Arc::new(Monitor::default());
        let input_latency = SharedSeconds::unknown();
        let (mut output_handoff, mut output_slot) = RingBuffer::<(OutputSide, Clock)>::new(1);
        let output_stream = {
            let monitor = Arc::clone(&monitor);
            let errors = Arc::clone(&monitor);
            let mut side: Option<(OutputSide, Clock)> = None;
            output_device
                .build_output_stream::<f32, _, _>(
                    output_config,
                    move |data, info| {
                        let started = Instant::now();
                        if side.is_none() {
                            side = output_slot.pop().ok();
                        }
                        if let Some((side, clock)) = side.as_mut() {
                            side.render(
                                data,
                                clock.seconds_at(started),
                                seconds(info.timestamp().playback),
                            );
                            monitor.record_callback(started.elapsed());
                        }
                    },
                    move |error| on_stream_error(&errors, &error, Direction::Output),
                    Some(OPEN_TIMEOUT),
                )
                .map_err(device_error)?
        };
        let clock = Clock::new(&output_stream);
        let output_period = output_stream
            .buffer_size()
            .unwrap_or(output_rate / 100)
            .max(1) as usize;

        let input = match input_device {
            Some((device, loopback)) => Some(open_input(&device, loopback, buffer_size, &monitor)?),
            None => None,
        };

        let info = StreamInfo {
            sample_rate: output_rate,
            max_block_frames: output_period,
            input_channels: config.input_channels,
            output_channels: config.output_channels,
            input_device: input.as_ref().map_or_else(String::new, |i| i.name.clone()),
            output_device: output_name,
            input_is_loopback: input.as_ref().is_some_and(|i| i.loopback),
        };
        monitor.set_budget(Duration::from_secs_f64(
            output_period as f64 / f64::from(output_rate),
        ));

        let (bridge_output, input_stream) = match input {
            Some(mut input) => {
                let (bridge_in, bridge_out) = bridge(
                    &BridgeConfig {
                        channels: config.input_channels,
                        input_rate: input.rate,
                        output_rate,
                        max_input_block: input.period,
                        max_output_block: output_period,
                    },
                    Arc::clone(&monitor),
                )?;
                let side = InputSide::new(
                    bridge_in,
                    input.device_channels,
                    input.rate,
                    Arc::clone(&input_latency),
                    Arc::clone(&monitor),
                );
                if input.handoff.push((side, clock)).is_err() {
                    unreachable!("the input handoff slot is empty");
                }
                (Some(bridge_out), Some(input.stream))
            }
            None => (None, None),
        };

        let process = build(&info);
        let side = OutputSide::new(OutputSetup {
            process,
            bridge: bridge_output,
            input_channels: config.input_channels,
            output_channels: config.output_channels,
            device_channels: usize::from(output_config.channels),
            rate: output_rate,
            max_block: output_period,
            input_device_latency: input_latency,
            monitor: Arc::clone(&monitor),
        });
        if output_handoff.push((side, clock)).is_err() {
            unreachable!("the output handoff slot is empty");
        }

        if let Some(stream) = &input_stream {
            stream.play().map_err(device_error)?;
        }
        output_stream.play().map_err(device_error)?;

        Ok(RunningStream::new(
            info,
            monitor,
            Box::new((output_stream, input_stream)),
        ))
    }
}

/// An input stream that is built but not started, waiting for its [`InputSide`].
struct OpenInput {
    stream: cpal::Stream,
    handoff: rtrb::Producer<(InputSide, Clock)>,
    name: String,
    rate: u32,
    device_channels: usize,
    period: usize,
    loopback: bool,
}

/// Builds the input stream at the device's own format, converting its samples to `f32`. With
/// `loopback`, `device` is an output device, captured at its mix format (cpal opens an input stream on
/// an output device in loopback mode), with the default period.
fn open_input(
    device: &cpal::Device,
    loopback: bool,
    buffer_size: BufferSize,
    monitor: &Arc<Monitor>,
) -> Result<OpenInput, BackendError> {
    let (format, buffer_size) = if loopback {
        (device.default_output_config(), BufferSize::Default)
    } else {
        (device.default_input_config(), buffer_size)
    };
    let format = format.map_err(device_error)?;
    let config = cpal::StreamConfig {
        channels: format.channels(),
        sample_rate: format.sample_rate(),
        buffer_size,
    };
    let (handoff, slot) = RingBuffer::<(InputSide, Clock)>::new(1);
    let errors = Arc::clone(monitor);
    let stream = match format.sample_format() {
        SampleFormat::F32 => build_input::<f32>(device, config, slot, errors),
        SampleFormat::I16 => build_input::<i16>(device, config, slot, errors),
        SampleFormat::I32 => build_input::<i32>(device, config, slot, errors),
        SampleFormat::I24 => build_input::<cpal::I24>(device, config, slot, errors),
        SampleFormat::U8 => build_input::<u8>(device, config, slot, errors),
        other => {
            return Err(BackendError::Unsupported(format!(
                "input sample format {other}"
            )));
        }
    }?;
    let period = stream
        .buffer_size()
        .unwrap_or(config.sample_rate / 100)
        .max(1) as usize;
    let name = if loopback {
        format!("{device} (loopback)")
    } else {
        device.to_string()
    };
    Ok(OpenInput {
        stream,
        handoff,
        name,
        rate: config.sample_rate,
        device_channels: usize::from(config.channels),
        period,
        loopback,
    })
}

fn build_input<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut slot: rtrb::Consumer<(InputSide, Clock)>,
    monitor: Arc<Monitor>,
) -> Result<cpal::Stream, BackendError>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let mut side: Option<(InputSide, Clock)> = None;
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data, info| {
                let now = Instant::now();
                if side.is_none() {
                    side = slot.pop().ok();
                }
                if let Some((side, clock)) = side.as_mut() {
                    side.capture(
                        data,
                        <f32 as FromSample<T>>::from_sample_,
                        clock.seconds_at(now),
                        seconds(info.timestamp().capture),
                    );
                }
            },
            move |error| on_stream_error(&monitor, &error, Direction::Input),
            Some(OPEN_TIMEOUT),
        )
        .map_err(device_error)
}

/// The output buffer size to ask WASAPI for, at `rate`: [`StreamConfig::output_buffer`] if set, else
/// [`DEFAULT_OUTPUT_BUFFER`] or `period_frames`, whichever is longer.
fn output_buffer_size(config: &StreamConfig, rate: u32) -> BufferSize {
    let frames = |duration: Duration| {
        let frames = (duration.as_secs_f64() * f64::from(rate)).round();
        frames.clamp(1.0, f64::from(u32::MAX)) as u32
    };
    BufferSize::Fixed(match config.output_buffer {
        Some(duration) => frames(duration),
        None => frames(DEFAULT_OUTPUT_BUFFER).max(config.period_frames.unwrap_or(0)),
    })
}

/// Counts dropouts and flags lost devices. Runs on the stream's thread.
fn on_stream_error(monitor: &Monitor, error: &cpal::Error, direction: Direction) {
    match error.kind() {
        ErrorKind::Xrun => match direction {
            Direction::Input => monitor.record_input_xrun(),
            Direction::Output => monitor.record_xrun(),
        },
        ErrorKind::DeviceNotAvailable | ErrorKind::StreamInvalidated => {
            monitor.set_device_lost(direction);
        }
        _ => {}
    }
}

/// Lists one device, or `None` if it disappeared meanwhile.
fn describe(
    device: &cpal::Device,
    direction: Direction,
    default: Option<&cpal::DeviceId>,
) -> Option<DeviceInfo> {
    let id = device.id().ok()?;
    let (format, ranges) = match direction {
        Direction::Input => (
            device.default_input_config().ok()?,
            device.supported_input_configs().ok()?.collect::<Vec<_>>(),
        ),
        Direction::Output => (
            device.default_output_config().ok()?,
            device.supported_output_configs().ok()?.collect::<Vec<_>>(),
        ),
    };
    let mut sample_rates: Vec<u32> = STANDARD_RATES
        .into_iter()
        .filter(|&rate| ranges.iter().any(|range| range.contains_rate(rate)))
        .collect();
    if !sample_rates.contains(&format.sample_rate()) {
        sample_rates.push(format.sample_rate());
        sample_rates.sort_unstable();
    }
    Some(DeviceInfo {
        id: DeviceId::new(id.to_string()),
        name: device.to_string(),
        direction,
        is_default: default == Some(&id),
        channels: format.channels(),
        sample_rates,
    })
}

/// The real time in a callback, in seconds on the clock of WASAPI's capture and playback timestamps.
///
/// cpal also passes a "callback" timestamp, but that is when the device last reported its position,
/// not when the callback runs. On an input it lags by up to a period (measured: 5 ms on average, up to
/// 11.5 ms, on a 10 ms period), and the lag differs between devices, so the bridge would misjudge how
/// much input is waiting and steer its fill too low. This clock reads the time itself.
///
/// Rust's `Instant` on Windows reads the same performance counter as WASAPI, so the two never drift
/// apart; only their zero points differ, and that offset is read once when the stream is built.
/// Reading it allocates nothing and never blocks.
#[derive(Clone, Copy)]
struct Clock {
    origin: Instant,
    origin_seconds: f64,
}

impl Clock {
    fn new(stream: &cpal::Stream) -> Self {
        let origin = Instant::now();
        Self {
            origin,
            origin_seconds: seconds(stream.now()),
        }
    }

    fn seconds_at(&self, instant: Instant) -> f64 {
        self.origin_seconds + instant.duration_since(self.origin).as_secs_f64()
    }
}

fn seconds(instant: StreamInstant) -> f64 {
    instant.as_nanos() as f64 * 1e-9
}

fn direction_name(direction: Direction) -> &'static str {
    match direction {
        Direction::Input => "input",
        Direction::Output => "output",
    }
}

fn device_error(error: cpal::Error) -> BackendError {
    match error.kind() {
        ErrorKind::UnsupportedConfig
        | ErrorKind::InvalidInput
        | ErrorKind::UnsupportedOperation => BackendError::Unsupported(error.to_string()),
        _ => BackendError::Device(error.to_string()),
    }
}

/// These open real devices, so they are ignored by default. Run them on a Windows machine with audio
/// with `cargo test -p backend -- --ignored`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Process, StreamState};
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
    use std::thread;

    #[test]
    fn the_output_buffer_defaults_to_20_ms() {
        let size = |output_buffer, period_frames| {
            output_buffer_size(
                &StreamConfig {
                    output_buffer,
                    period_frames,
                    ..StreamConfig::default()
                },
                48_000,
            )
        };
        assert_eq!(size(None, None), BufferSize::Fixed(960));
        assert_eq!(size(None, Some(256)), BufferSize::Fixed(960), "never shallower");
        assert_eq!(size(None, Some(2048)), BufferSize::Fixed(2048), "a longer period wins");
        assert_eq!(
            size(Some(Duration::from_millis(10)), Some(2048)),
            BufferSize::Fixed(480),
            "a set buffer wins over both"
        );
    }

    #[test]
    #[ignore = "uses the machine's audio devices"]
    fn lists_input_and_output_devices_with_one_default_each() {
        let devices = WasapiBackend::new().unwrap().devices().unwrap();
        for device in &devices {
            println!(
                "{:?} {}{} — {} ch, {:?} Hz — {}",
                device.direction,
                device.name,
                if device.is_default { " (default)" } else { "" },
                device.channels,
                device.sample_rates,
                device.id.as_str()
            );
        }
        for direction in [Direction::Input, Direction::Output] {
            let defaults = devices
                .iter()
                .filter(|d| d.direction == direction && d.is_default)
                .count();
            assert_eq!(defaults, 1, "one default {direction:?} device");
        }
        let outputs = devices
            .iter()
            .filter(|d| d.direction == Direction::Output)
            .count();
        let loopbacks: Vec<_> = devices
            .iter()
            .filter(|d| d.id.as_str().starts_with(LOOPBACK_PREFIX))
            .collect();
        assert_eq!(loopbacks.len(), outputs, "one loopback input per output");
        assert!(
            loopbacks
                .iter()
                .all(|d| d.direction == Direction::Input && !d.is_default)
        );
    }

    /// Plays a one-sample click at -54 dBFS (inaudible) into the test output every quarter second
    /// and captures that same output in loopback as the input: no cable, no microphone. Each click must
    /// come back, a steady time after it was played (within 1 ms from click to click once the bridge
    /// has primed), with no dropouts and no bridge faults. Other sound playing on that output at the
    /// same time can be mistaken for a click.
    #[test]
    #[ignore = "uses the machine's audio output"]
    fn loopback_capture_hears_the_output_after_a_steady_delay() {
        let backend = WasapiBackend::new().unwrap();
        let output_id = match test_output() {
            DeviceChoice::Id(id) => id,
            DeviceChoice::Default => {
                backend
                    .devices()
                    .unwrap()
                    .into_iter()
                    .find(|d| d.direction == Direction::Output && d.is_default)
                    .expect("a default output")
                    .id
            }
        };
        let config = StreamConfig {
            input: DeviceChoice::Id(DeviceId::new(format!(
                "{LOOPBACK_PREFIX}{}",
                output_id.as_str()
            ))),
            output: DeviceChoice::Id(output_id),
            ..StreamConfig::default()
        };

        const LEVEL: f32 = 0.002;
        let (returned, shortest, longest) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicI64::new(i64::MAX)),
            Arc::new(AtomicI64::new(i64::MIN)),
        );
        let stream = backend
            .start(&config, {
                let (returned, shortest, longest) = (
                    Arc::clone(&returned),
                    Arc::clone(&shortest),
                    Arc::clone(&longest),
                );
                Box::new(move |info: &StreamInfo| -> Box<dyn Process> {
                    let every = u64::from(info.sample_rate / 4);
                    let settled = u64::from(info.sample_rate) * 2;
                    let (mut frame, mut clicked) = (0u64, None::<u64>);
                    let mut loudest = (0u64, 0.0f32);
                    Box::new(move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
                        for n in 0..outs[0].len() {
                            let level = ins[0][n].abs();
                            if level > loudest.1 {
                                loudest = (frame, level);
                            }
                            if frame % every == 0 {
                                if let Some(at) = clicked
                                    && loudest.1 > LEVEL / 8.0
                                {
                                    returned.fetch_add(1, Ordering::Relaxed);
                                    if at >= settled {
                                        let trip = loudest.0 as i64 - at as i64;
                                        shortest.fetch_min(trip, Ordering::Relaxed);
                                        longest.fetch_max(trip, Ordering::Relaxed);
                                    }
                                }
                                for out in outs.iter_mut() {
                                    out[n] = LEVEL;
                                }
                                clicked = Some(frame);
                                loudest = (0, 0.0);
                            }
                            frame += 1;
                        }
                    })
                })
            })
            .unwrap();
        thread::sleep(Duration::from_secs(8));
        let info = stream.info().clone();
        let health = stream.health();
        let latency = stream.latency();
        drop(stream);

        let (shortest, longest) = (
            shortest.load(Ordering::Relaxed),
            longest.load(Ordering::Relaxed),
        );
        let rate = f64::from(info.sample_rate);
        let ms = |frames: i64| frames as f64 / rate * 1e3;
        println!(
            "{info:?}
{health:?}
{latency:?}"
        );
        println!(
            "{} clicks came back; after 2 s, {:.2} to {:.2} ms after they were played",
            returned.load(Ordering::Relaxed),
            ms(shortest),
            ms(longest)
        );
        assert!(info.input_is_loopback);
        assert!(
            returned.load(Ordering::Relaxed) >= 25,
            "the clicks did not come back"
        );
        assert!(shortest > 0 && ms(longest) < 500.0);
        assert!(
            ms(longest - shortest) <= 1.0,
            "the delay moved by {:.2} ms",
            ms(longest - shortest)
        );
        assert_eq!(
            (health.xruns, health.ring_underruns, health.ring_overflows),
            (0, 0, 0)
        );
    }

    /// Plays silence on the test output (see [`test_output`]) for two seconds, with no input, so the
    /// microphone stays off.
    #[test]
    #[ignore = "uses the machine's audio devices"]
    fn output_runs_cleanly_for_two_seconds() {
        run_for_two_seconds(StreamConfig {
            input_channels: 0,
            output: test_output(),
            ..StreamConfig::default()
        });
    }

    /// Stalls one output callback for half a second on the test output, longer than any device
    /// queues (a Bluetooth output holds about 250 ms). The device plays silence, and that must count
    /// as exactly one dropout.
    #[test]
    #[ignore = "uses the machine's audio devices"]
    fn a_stalled_callback_counts_as_one_dropout() {
        let backend = WasapiBackend::new().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let stream = backend
            .start(
                &StreamConfig {
                    input_channels: 0,
                    output: test_output(),
                    ..StreamConfig::default()
                },
                {
                    let calls = Arc::clone(&calls);
                    Box::new(move |_: &StreamInfo| -> Box<dyn Process> {
                        Box::new(move |_: &[&[f32]], _: &mut [&mut [f32]]| {
                            if calls.fetch_add(1, Ordering::Relaxed) == 100 {
                                thread::sleep(Duration::from_millis(500));
                            }
                        })
                    })
                },
            )
            .unwrap();
        thread::sleep(Duration::from_secs(3));
        let health = stream.health();
        println!(
            "{:?}
{health:?}",
            stream.info()
        );
        assert!(
            calls.load(Ordering::Relaxed) > 200,
            "the callback ran on after the stall"
        );
        assert_eq!(health.xruns, 1);
    }

    /// Opens an input and the test output for two seconds, playing silence. The input is the
    /// device named by [`test_input`] (the default input, usually the microphone, if none is set).
    #[test]
    #[ignore = "uses the machine's audio devices, including an input (see test_input)"]
    fn input_and_output_run_cleanly_for_two_seconds() {
        let health = run_for_two_seconds(StreamConfig {
            input: test_input(),
            output: test_output(),
            ..StreamConfig::default()
        });
        assert_eq!(health.ring_underruns, 0);
    }

    /// Runs an input (see [`test_input`]) and the test output for a minute. After the first 10 seconds
    /// there must be no dropouts and the bridge between them must never run dry or overflow; its
    /// drift estimate must settle: over the last 30 seconds it may wander, but not trend. A biased fill
    /// estimate shows up here as underruns about once a second and a drift estimate that climbs to the
    /// 5000 ppm cap; two seconds are too short to see it.
    ///
    /// The first 10 seconds are exempt because a Bluetooth output can stop asking for audio for most
    /// of a second while its link starts; the input runs on and the ring overflows. That is the device,
    /// not the bridge, and the bridge recovers on its own. Those counts are printed.
    #[test]
    #[ignore = "uses the machine's audio devices, including an input (see test_input); takes a minute"]
    fn input_and_output_hold_the_bridge_steady_for_a_minute() {
        let backend = WasapiBackend::new().unwrap();
        let config = StreamConfig {
            input: test_input(),
            output: test_output(),
            ..StreamConfig::default()
        };
        let stream = backend
            .start(
                &config,
                Box::new(|_: &StreamInfo| -> Box<dyn Process> {
                    Box::new(|_: &[&[f32]], _: &mut [&mut [f32]]| {})
                }),
            )
            .unwrap();
        println!("{:?}", stream.info());
        let events = |h: &crate::Health| (h.xruns, h.ring_underruns, h.ring_overflows);
        let mut start_up = (0, 0, 0);
        let mut settled = Vec::new();
        for second in 1..=60 {
            thread::sleep(Duration::from_secs(1));
            let health = stream.health();
            if second % 10 == 0 {
                println!("{second:2} s: {health:?} {:?}", stream.latency());
            }
            if second == 10 {
                start_up = events(&health);
            }
            if second > 30 {
                settled.push(health.drift_ppm);
            }
        }
        let health = stream.health();
        assert_eq!(health.state, StreamState::Running);
        assert_eq!(
            events(&health),
            start_up,
            "dropouts, ring underruns, ring overflows after the first 10 s (at 10 s: {start_up:?})"
        );
        let (low, high) = settled
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), &d| (lo.min(d), hi.max(d)));
        assert!(
            high - low < 300.0 && low > -1000.0 && high < 1000.0,
            "drift estimate over the last 30 s ranged from {low:.0} to {high:.0} ppm"
        );
        let latency = stream.latency();
        let input_ms = f64::from(latency.input_frames) / f64::from(stream.info().sample_rate) * 1e3;
        assert!(
            input_ms > 0.0 && input_ms < 500.0,
            "input latency {input_ms} ms"
        );
    }

    /// The input device for the duplex hardware tests: the device ID in the `TAPE_LOOPER_TEST_INPUT`
    /// environment variable (as `lists_input_and_output_devices_with_one_default_each` prints them),
    /// or the default input. Pointing it at a virtual input (such as a VB-Audio cable) keeps the
    /// microphone off.
    fn test_input() -> DeviceChoice {
        device_from_env("TAPE_LOOPER_TEST_INPUT")
    }

    /// The output device for the hardware tests: the device ID in the `TAPE_LOOPER_TEST_OUTPUT`
    /// environment variable, or the default output.
    fn test_output() -> DeviceChoice {
        device_from_env("TAPE_LOOPER_TEST_OUTPUT")
    }

    fn device_from_env(variable: &str) -> DeviceChoice {
        std::env::var(variable).map_or(DeviceChoice::Default, |id| {
            DeviceChoice::Id(DeviceId::new(id))
        })
    }

    fn run_for_two_seconds(config: StreamConfig) -> crate::Health {
        let calls = Arc::new(AtomicU64::new(0));
        let oversized = Arc::new(AtomicU64::new(0));
        let backend = WasapiBackend::new().unwrap();
        let stream = backend
            .start(&config, {
                let (calls, oversized) = (Arc::clone(&calls), Arc::clone(&oversized));
                Box::new(move |info: &StreamInfo| -> Box<dyn Process> {
                    let max = info.max_block_frames;
                    Box::new(move |_: &[&[f32]], outs: &mut [&mut [f32]]| {
                        if outs[0].len() > max {
                            oversized.fetch_add(1, Ordering::Relaxed);
                        }
                        calls.fetch_add(1, Ordering::Relaxed);
                    })
                })
            })
            .unwrap();
        thread::sleep(Duration::from_secs(2));

        let health = stream.health();
        let latency = stream.latency();
        println!("{:?}\n{health:?}\n{latency:?}", stream.info());
        assert_eq!(health.state, StreamState::Running);
        assert!(calls.load(Ordering::Relaxed) > 100, "the callback ran");
        assert_eq!(oversized.load(Ordering::Relaxed), 0);
        assert_eq!(health.xruns, 0);
        assert!(health.worst_callback_us < health.budget_us);
        let rate = f64::from(stream.info().sample_rate);
        let output_ms = f64::from(latency.output_frames) / rate * 1e3;
        assert!(
            output_ms > 0.0 && output_ms < 500.0,
            "output latency {output_ms} ms"
        );
        if config.input_channels > 0 {
            let input_ms = f64::from(latency.input_frames) / rate * 1e3;
            assert!(
                input_ms > 0.0 && input_ms < 500.0,
                "input latency {input_ms} ms"
            );
        }
        health
    }
}
