//! Running the engine on an audio backend: opening the devices from the config, building the engine at
//! the agreed sample rate and block size, and keeping its latency offset current.
//!
//! The UI, `soak` and `loopback-test` all go through [`Audio`], so the subcommands test the same path
//! the window uses.

use std::fmt;

use assert_no_alloc::assert_no_alloc;
use backend::{
    AudioBackend, BackendError, DeviceChoice, DeviceInfo, Direction, Health, Latency, NullBackend,
    Process, RunningStream, SimBackend, StreamConfig, StreamInfo,
};
use engine::{Command, Engine, EngineConfig, Remote, TrackState, TrackStatus};

use crate::config::Config;
use crate::latency::LatencyOffset;

/// Which audio backend to run on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BackendChoice {
    /// The audio system of this OS (see [`open_backend`]).
    #[default]
    System,
    /// No audio device: silent input, discarded output.
    Null,
    /// Two simulated devices on separate clocks with a cable from the output back to the input
    /// (`backend::SimBackend`), so `soak` and `loopback-test` run without hardware.
    Sim {
        /// How much faster the input clock runs than the output clock, in ppm.
        drift_ppm: f64,
        /// The cable's own delay in milliseconds, which no timestamp shows.
        cable_ms: f64,
    },
}

/// Opens the chosen backend. [`BackendChoice::System`] is WASAPI on Windows and a PipeWire node on
/// Linux; other systems get the [`NullBackend`].
pub fn open_backend(choice: BackendChoice) -> Result<Box<dyn AudioBackend>, BackendError> {
    match choice {
        BackendChoice::System => {}
        BackendChoice::Null => return Ok(Box::new(NullBackend::new())),
        BackendChoice::Sim {
            drift_ppm,
            cable_ms,
        } => {
            let cable = std::time::Duration::from_secs_f64(cable_ms.max(0.0) * 1e-3);
            return Ok(Box::new(
                SimBackend::new()
                    .with_drift_ppm(drift_ppm)
                    .with_cable_delay(cable),
            ));
        }
    }
    #[cfg(windows)]
    {
        Ok(Box::new(backend::WasapiBackend::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(backend::PipeWireBackend::new()))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(Box::new(NullBackend::new()))
    }
}

/// The engine running on a backend's audio thread, and the handles the UI needs.
///
/// Audio runs while this exists. Like the [`RunningStream`] inside it, it stays on the thread that
/// started it.
pub struct Audio {
    stream: RunningStream,
    remote: Remote,
    offset: LatencyOffset,
    trim_ms: f32,
    notes: Vec<String>,
}

impl Audio {
    /// Opens the devices named in `config` and starts the engine on them. A device the config names
    /// but the backend does not list (unplugged, or a stale ID) falls back to the system default, and
    /// [`notes`](Self::notes) says so.
    ///
    /// `after_engine`, if given, runs on the audio thread right after the engine in every block, sees
    /// the same inputs and the engine's outputs, and may add to them. `loopback-test` uses it to inject
    /// and capture its click. It must follow the audio thread's rules.
    pub fn start(
        backend: &dyn AudioBackend,
        config: &Config,
        after_engine: Option<Box<dyn Process>>,
    ) -> Result<Audio, BackendError> {
        Self::start_stream(
            backend,
            config.stream_config(),
            config.latency_trim_ms,
            after_engine,
        )
    }

    /// Like [`start`](Self::start), but asks the backend for `stream_config` (a device it does not list
    /// still falls back to the default), with `trim_ms` as the latency trim. `loopback-test --wire`
    /// uses it to ask for a PipeWire node wired to itself.
    pub fn start_stream(
        backend: &dyn AudioBackend,
        mut stream_config: StreamConfig,
        trim_ms: f32,
        after_engine: Option<Box<dyn Process>>,
    ) -> Result<Audio, BackendError> {
        let mut notes = Vec::new();
        let devices = backend.devices()?;
        fall_back_if_missing(&mut stream_config, &devices, &mut notes);

        let mut remote = None;
        let stream = backend.start(
            &stream_config,
            Box::new(|info: &StreamInfo| {
                let (engine, handle) = Engine::new(EngineConfig {
                    sample_rate: info.sample_rate,
                    max_block_frames: info.max_block_frames,
                    ..EngineConfig::default()
                });
                remote = Some(handle);
                Box::new(EngineProcess {
                    engine,
                    after_engine,
                })
            }),
        )?;
        let remote = remote.expect("the backend calls build before it returns a stream");

        let mut audio = Audio {
            stream,
            remote,
            offset: LatencyOffset::new(),
            trim_ms,
            notes,
        };
        audio.update_latency_offset(TrackState::Empty);
        Ok(audio)
    }

    /// Queues a command for the engine. Returns `false` if the queue was full and it was dropped.
    pub fn send(&mut self, command: Command) -> bool {
        self.remote.send(command).is_ok()
    }

    /// The track's latest state. Each read resets the peak meters.
    pub fn status(&self) -> TrackStatus {
        self.remote.status()
    }

    /// What the backend agreed when it started: sample rate, block size, device names.
    pub fn info(&self) -> &StreamInfo {
        self.stream.info()
    }

    /// The backend's health counters.
    pub fn health(&self) -> Health {
        self.stream.health()
    }

    /// The round-trip latency the backend measures.
    pub fn latency(&self) -> Latency {
        self.stream.latency()
    }

    /// The manual trim added to the measured latency, in milliseconds.
    pub fn trim_ms(&self) -> f32 {
        self.trim_ms
    }

    /// Changes the trim. The engine gets the new offset on the next
    /// [`update_latency_offset`](Self::update_latency_offset) when it is not recording.
    pub fn set_trim_ms(&mut self, trim_ms: f32) {
        self.trim_ms = trim_ms;
    }

    /// The offset the engine places overdubs with, in frames, once one has been sent.
    pub fn latency_offset_frames(&self) -> Option<u32> {
        self.offset.current()
    }

    /// Sends the engine a new latency offset (measured latency plus trim) if it changed, unless the
    /// track is recording onto tape. Call it regularly, with the state from the latest
    /// [`status`](Self::status): the UI does it every frame.
    pub fn update_latency_offset(&mut self, state: TrackState) {
        let rate = self.info().sample_rate;
        if let Some(frames) = self.offset.due(self.latency(), self.trim_ms, rate, state)
            && self.send(Command::SetLatencyOffset { frames })
        {
            self.offset.sent(frames);
        }
    }

    /// Things the user should know about how audio was opened, such as a remembered device that was
    /// not found.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }
}

/// Replaces a configured device the backend does not list with the system default, with a note.
fn fall_back_if_missing(
    config: &mut StreamConfig,
    devices: &[DeviceInfo],
    notes: &mut Vec<String>,
) {
    for (choice, direction) in [
        (&mut config.input, Direction::Input),
        (&mut config.output, Direction::Output),
    ] {
        if let DeviceChoice::Id(id) = choice
            && !devices
                .iter()
                .any(|d| d.direction == direction && &d.id == id)
        {
            notes.push(format!(
                "The chosen {} device ({}) was not found, so the default is used instead. It may be \
                 unplugged, or its ID may have changed (`tape-looper devices` lists the current IDs).",
                DirectionName(direction),
                id.as_str()
            ));
            *choice = DeviceChoice::Default;
        }
    }
}

struct DirectionName(Direction);

impl fmt::Display for DirectionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            Direction::Input => "input",
            Direction::Output => "output",
        })
    }
}

/// What runs on the audio thread: the engine, then the optional extra stage. In debug builds the whole
/// block runs under `assert_no_alloc`, so an allocation on the audio thread aborts the app with a
/// message instead of going unnoticed.
struct EngineProcess {
    engine: Engine,
    after_engine: Option<Box<dyn Process>>,
}

impl Process for EngineProcess {
    fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]]) {
        assert_no_alloc(|| {
            self.engine.process(inputs, outputs);
            if let Some(stage) = &mut self.after_engine {
                stage.process(inputs, outputs);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::DeviceId;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < give_up, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_engine_runs_on_the_backend_and_obeys_commands() {
        let mut audio = Audio::start(&NullBackend::new(), &Config::default(), None).unwrap();
        assert_eq!(audio.info().sample_rate, 48_000);
        assert!(audio.notes().is_empty());

        assert!(audio.send(Command::Record));
        wait_for("the first take", || {
            audio.status().state == TrackState::FirstTake
        });
        wait_for("some tape", || audio.status().length_frames >= 4_800);
        assert!(audio.send(Command::Record));
        wait_for("the loop", || audio.status().state == TrackState::Playing);
    }

    #[test]
    fn the_latency_offset_is_the_reported_round_trip_plus_the_trim() {
        let backend = NullBackend::new().with_latency(Latency {
            input_frames: 240,
            output_frames: 720,
        });
        let config = Config {
            latency_trim_ms: 1.0,
            ..Config::default()
        };
        let mut audio = Audio::start(&backend, &config, None).unwrap();
        assert_eq!(audio.latency_offset_frames(), Some(960 + 48));

        audio.set_trim_ms(-1.0);
        audio.update_latency_offset(TrackState::Recording);
        assert_eq!(
            audio.latency_offset_frames(),
            Some(1008),
            "held while recording"
        );
        audio.update_latency_offset(TrackState::Playing);
        assert_eq!(audio.latency_offset_frames(), Some(960 - 48));
    }

    #[test]
    fn a_remembered_device_that_is_gone_falls_back_to_the_default() {
        let config = Config {
            input_device: Some("unplugged-interface".to_owned()),
            output_device: Some("null-output".to_owned()),
            ..Config::default()
        };
        let audio = Audio::start(&NullBackend::new(), &config, None).unwrap();
        assert_eq!(audio.notes().len(), 1);
        assert!(audio.notes()[0].contains("input device"));
        assert!(audio.notes()[0].contains("unplugged-interface"));
        // The ID may come from the command line as well as the config file: the note must not
        // claim one or the other.
        assert!(!audio.notes()[0].contains("config file"));
    }

    #[test]
    fn devices_that_are_listed_are_used_as_they_are() {
        let mut config = Config {
            input_device: Some("null-input".to_owned()),
            output_device: Some("null-output".to_owned()),
            ..Config::default()
        }
        .stream_config();
        let mut notes = Vec::new();
        let devices = NullBackend::new().devices().unwrap();
        fall_back_if_missing(&mut config, &devices, &mut notes);
        assert!(notes.is_empty());
        assert_eq!(config.input, DeviceChoice::Id(DeviceId::new("null-input")));
        assert_eq!(
            config.output,
            DeviceChoice::Id(DeviceId::new("null-output"))
        );
    }

    #[test]
    fn the_extra_stage_runs_after_the_engine_on_every_block() {
        let blocks = Arc::new(AtomicU64::new(0));
        let stage: Box<dyn Process> = {
            let blocks = Arc::clone(&blocks);
            Box::new(move |_: &[&[f32]], outputs: &mut [&mut [f32]]| {
                // The engine has already written its (silent) output.
                if outputs.iter().all(|ch| ch.iter().all(|&s| s == 0.0)) {
                    blocks.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        let audio = Audio::start(&NullBackend::new(), &Config::default(), Some(stage)).unwrap();
        wait_for("ten blocks", || blocks.load(Ordering::Relaxed) >= 10);
        assert!(audio.health().callbacks >= 10);
    }
}
