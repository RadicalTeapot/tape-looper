//! A backend with no audio hardware: a timer thread that calls the process callback at real-time pace
//! with silent input and throws the output away.
//!
//! It runs on every OS. The app uses it to run without an audio device (on a build machine, or when no
//! device is available), and its tests use it to drive the whole app without hardware.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::process::{Planar, call_process};
use crate::stream::Monitor;
use crate::{
    AudioBackend, BackendError, BuildProcess, DeviceChoice, DeviceId, DeviceInfo, Direction,
    Latency, Process, RunningStream, StreamConfig, StreamInfo, check_channels,
};

const INPUT_ID: &str = "null-input";
const OUTPUT_ID: &str = "null-output";

/// A backend with no audio hardware: a timer thread calls the process callback at real-time pace with
/// silent input and throws the output away.
///
/// It runs on every OS. The app uses it to run without an audio device, and tests use it to drive the
/// whole app without hardware.
///
/// Defaults to 48 kHz with a 480-frame (10 ms) period, like a typical WASAPI shared-mode device.
#[derive(Clone, Debug)]
pub struct NullBackend {
    sample_rate: u32,
    period_frames: u32,
    latency: Latency,
}

impl NullBackend {
    /// A null backend at 48 kHz with a 480-frame period, reporting zero latency.
    pub fn new() -> Self {
        Self {
            sample_rate: 48_000,
            period_frames: 480,
            latency: Latency::default(),
        }
    }

    /// Makes streams report this latency, to exercise latency compensation without hardware.
    pub fn with_latency(mut self, latency: Latency) -> Self {
        self.latency = latency;
        self
    }
}

impl Default for NullBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for NullBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>, BackendError> {
        let device = |id: &str, name: &str, direction| DeviceInfo {
            id: DeviceId::new(id),
            name: name.to_owned(),
            direction,
            is_default: true,
            channels: 2,
            sample_rates: vec![44_100, 48_000, 96_000],
        };
        Ok(vec![
            device(INPUT_ID, "Null input (silence)", Direction::Input),
            device(OUTPUT_ID, "Null output (discarded)", Direction::Output),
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
        let sample_rate = config.sample_rate.unwrap_or(self.sample_rate);
        let period_frames = config.period_frames.unwrap_or(self.period_frames);
        if sample_rate == 0 || period_frames == 0 {
            return Err(BackendError::Unsupported(format!(
                "sample rate {sample_rate} Hz with a {period_frames}-frame period"
            )));
        }

        let info = StreamInfo {
            sample_rate,
            max_block_frames: period_frames as usize,
            input_channels: config.input_channels,
            output_channels: config.output_channels,
            input_device: "Null input (silence)".to_owned(),
            output_device: "Null output (discarded)".to_owned(),
        };
        let period = Duration::from_secs_f64(f64::from(period_frames) / f64::from(sample_rate));
        let monitor = Arc::new(Monitor::new(period));
        monitor.set_latency(self.latency);

        let process = build(&info);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (info, monitor, stop) = (info.clone(), Arc::clone(&monitor), Arc::clone(&stop));
            thread::Builder::new()
                .name("null-audio".to_owned())
                .spawn(move || run(process, &info, period, &monitor, &stop))
                .map_err(|e| {
                    BackendError::Device(format!("could not start the audio thread: {e}"))
                })?
        };

        Ok(RunningStream::new(
            info,
            monitor,
            Box::new(NullStream {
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

/// The null audio thread: one process call per period, paced against a clock. Counts an xrun when the
/// thread falls more than a period behind.
fn run(
    mut process: Box<dyn Process>,
    info: &StreamInfo,
    period: Duration,
    monitor: &Monitor,
    stop: &AtomicBool,
) {
    let input = Planar::new(info.input_channels, info.max_block_frames);
    let mut output = Planar::new(info.output_channels, info.max_block_frames);
    let mut deadline = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let started = Instant::now();
        call_process(process.as_mut(), &input, &mut output, info.max_block_frames);
        monitor.record_callback(started.elapsed());

        deadline += period;
        let now = Instant::now();
        if now > deadline + period {
            monitor.record_xrun();
            deadline = now;
        } else if deadline > now {
            thread::sleep(deadline - now);
        }
    }
}

/// Keeps the null audio thread alive; dropping it stops and joins the thread.
struct NullStream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for NullStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            // A panic in the process callback has already been reported on that thread.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_CHANNELS, StreamState};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;

    /// Boxes a closure as a process callback (closures need the `FnMut` bound to infer their signature).
    fn boxed<F>(f: F) -> Box<dyn Process>
    where
        F: FnMut(&[&[f32]], &mut [&mut [f32]]) + Send + 'static,
    {
        Box::new(f)
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < give_up, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn lists_one_default_device_per_direction() {
        let devices = NullBackend::new().devices().unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().all(|d| d.is_default));
        assert_eq!(devices[0].direction, Direction::Input);
        assert_eq!(devices[1].direction, Direction::Output);
    }

    #[test]
    fn builds_once_with_the_agreed_info_then_calls_process_with_that_shape() {
        let config = StreamConfig {
            input_channels: 1,
            output_channels: 4,
            sample_rate: Some(44_100),
            period_frames: Some(128),
            ..StreamConfig::default()
        };
        let built_with = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicU64::new(0));
        let bad_calls = Arc::new(AtomicU64::new(0));

        let stream = NullBackend::new()
            .start(&config, {
                let (built_with, calls, bad_calls) = (
                    Arc::clone(&built_with),
                    Arc::clone(&calls),
                    Arc::clone(&bad_calls),
                );
                Box::new(move |info: &StreamInfo| {
                    built_with.lock().unwrap().push(info.clone());
                    boxed(move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
                        let shape_ok = ins.len() == 1
                            && outs.len() == 4
                            && ins
                                .iter()
                                .all(|ch| ch.len() == 128 && ch.iter().all(|&s| s == 0.0))
                            && outs
                                .iter()
                                .all(|ch| ch.len() == 128 && ch.iter().all(|&s| s == 0.0));
                        if !shape_ok {
                            bad_calls.fetch_add(1, Ordering::Relaxed);
                        }
                        // Dirty the outputs: the next call must still get silence.
                        for ch in outs.iter_mut() {
                            ch.fill(1.0);
                        }
                        calls.fetch_add(1, Ordering::Relaxed);
                    })
                })
            })
            .unwrap();

        wait_for(|| calls.load(Ordering::Relaxed) >= 5);
        let built_with = built_with.lock().unwrap();
        assert_eq!(built_with.len(), 1, "build runs exactly once");
        assert_eq!(&built_with[0], stream.info());
        assert_eq!(stream.info().sample_rate, 44_100);
        assert_eq!(stream.info().max_block_frames, 128);
        assert_eq!(bad_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dropping_the_stream_stops_audio() {
        let calls = Arc::new(AtomicU64::new(0));
        let stream = NullBackend::new()
            .start(&StreamConfig::default(), {
                let calls = Arc::clone(&calls);
                Box::new(move |_: &StreamInfo| {
                    boxed(move |_: &[&[f32]], _: &mut [&mut [f32]]| {
                        calls.fetch_add(1, Ordering::Relaxed);
                    })
                })
            })
            .unwrap();
        wait_for(|| calls.load(Ordering::Relaxed) >= 2);

        drop(stream);
        let after_drop = calls.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(calls.load(Ordering::Relaxed), after_drop);
    }

    #[test]
    fn reports_health_and_the_configured_latency() {
        let latency = Latency {
            input_frames: 240,
            output_frames: 960,
        };
        let stream = NullBackend::new()
            .with_latency(latency)
            .start(
                &StreamConfig::default(),
                Box::new(|_: &StreamInfo| boxed(|_: &[&[f32]], _: &mut [&mut [f32]]| {})),
            )
            .unwrap();
        wait_for(|| stream.health().callbacks >= 3);

        let health = stream.health();
        assert_eq!(health.state, StreamState::Running);
        assert_eq!(health.budget_us, 10_000); // 480 frames at 48 kHz
        assert!(health.worst_callback_us < health.budget_us);
        assert_eq!(stream.latency(), latency);
    }

    #[test]
    fn rejects_unknown_devices_and_impossible_configs() {
        let backend = NullBackend::new();
        let start = |config: StreamConfig| {
            backend
                .start(
                    &config,
                    Box::new(|_: &StreamInfo| boxed(|_: &[&[f32]], _: &mut [&mut [f32]]| {})),
                )
                .err()
        };

        let missing = DeviceId::new("no-such-device");
        assert_eq!(
            start(StreamConfig {
                output: DeviceChoice::Id(missing.clone()),
                ..StreamConfig::default()
            }),
            Some(BackendError::DeviceNotFound(missing))
        );
        assert!(matches!(
            start(StreamConfig {
                input_channels: MAX_CHANNELS + 1,
                ..StreamConfig::default()
            }),
            Some(BackendError::Unsupported(_))
        ));
        assert!(matches!(
            start(StreamConfig {
                output_channels: 0,
                ..StreamConfig::default()
            }),
            Some(BackendError::Unsupported(_))
        ));
        assert!(matches!(
            start(StreamConfig {
                period_frames: Some(0),
                ..StreamConfig::default()
            }),
            Some(BackendError::Unsupported(_))
        ));
    }
}
