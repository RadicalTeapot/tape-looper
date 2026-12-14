//! `tape-looper soak`: runs the engine on the real devices for a long time under randomised commands,
//! mostly recording and overdubbing, and fails on any dropout or bridge fault.
//!
//! This is the check for two POC 1 exit criteria: 30 minutes without xruns at the default period, and
//! (with two different devices on Windows) 30 minutes without the bridge's ring running dry or
//! overflowing. The first seconds are a warm-up that does not count: a Bluetooth output can stall for
//! most of a second while its link starts. Debug builds also abort on any allocation on the audio
//! thread, so a debug soak checks that rule under load.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use backend::{Health, StreamState};
use engine::{Command, ParamId, TrackState};

use crate::audio::Audio;
use crate::readout;

/// How long and how fast to soak.
#[derive(Clone, Debug, PartialEq)]
pub struct SoakOptions {
    /// How long the counted part runs, after the warm-up.
    pub duration: Duration,
    /// How long to run before counting faults.
    pub warm_up: Duration,
    /// Shortest and longest wait between commands. A first take lasts up to twice the longest.
    pub step: (Duration, Duration),
    /// Seed for the command script, so a failing run can be repeated.
    pub seed: u64,
    /// How often to print a progress line.
    pub progress_every: Duration,
}

impl Default for SoakOptions {
    /// 30 minutes after a 10-second warm-up, a command every 0.3 to 3 seconds, progress every minute.
    fn default() -> Self {
        Self {
            duration: Duration::from_secs(30 * 60),
            warm_up: Duration::from_secs(10),
            step: (Duration::from_millis(300), Duration::from_secs(3)),
            seed: 0x7A9E_100F,
            progress_every: Duration::from_secs(60),
        }
    }
}

/// What a soak run saw.
#[derive(Clone, Debug, PartialEq)]
pub struct SoakReport {
    /// How long the counted part ran (less than asked for if a device was lost).
    pub counted: Duration,
    /// How long it was meant to run.
    pub planned: Duration,
    /// Health at the end of the warm-up.
    pub at_warm_up: Health,
    /// Health at the end.
    pub at_end: Health,
    /// Commands sent.
    pub commands: usize,
    /// Commands the engine's queue refused (it was full: the engine stopped taking commands).
    pub refused: usize,
    /// Counted time spent recording (first takes and overdubs).
    pub recording: Duration,
}

impl SoakReport {
    /// Why the run failed; empty if it passed.
    pub fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        if let StreamState::DeviceLost(direction) = self.at_end.state {
            failures.push(format!("the {direction:?} device was lost"));
        }
        if self.counted < self.planned {
            failures.push(format!(
                "stopped after {:.0} s of {:.0} s",
                self.counted.as_secs_f64(),
                self.planned.as_secs_f64()
            ));
        }
        let counted = |name: &str, end: u64, start: u64| {
            (end > start).then(|| format!("{} {name} after the warm-up", end - start))
        };
        failures.extend(counted("xruns", self.at_end.xruns, self.at_warm_up.xruns));
        failures.extend(counted(
            "ring underruns (the bridge ran dry)",
            self.at_end.ring_underruns,
            self.at_warm_up.ring_underruns,
        ));
        failures.extend(counted(
            "ring overflows",
            self.at_end.ring_overflows,
            self.at_warm_up.ring_overflows,
        ));
        if self.refused > 0 {
            failures.push(format!("{} commands refused by a full queue", self.refused));
        }
        if self.recording.is_zero() {
            failures.push("the track never recorded".to_owned());
        }
        failures
    }

    /// Whether the run passed.
    pub fn passed(&self) -> bool {
        self.failures().is_empty()
    }
}

impl fmt::Display for SoakReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let percent = 100.0 * self.recording.as_secs_f64() / self.counted.as_secs_f64().max(1e-9);
        writeln!(
            f,
            "Soaked {:.0} s after the warm-up: {} commands, recording {percent:.0}% of the time.",
            self.counted.as_secs_f64(),
            self.commands
        )?;
        writeln!(f, "At warm-up: {}", readout::health(&self.at_warm_up))?;
        writeln!(f, "At end:     {}", readout::health(&self.at_end))?;
        let failures = self.failures();
        if failures.is_empty() {
            write!(f, "PASS")
        } else {
            write!(f, "FAIL: {}", failures.join("; "))
        }
    }
}

/// Runs a soak on `audio`, calling `progress` with a line every
/// [`progress_every`](SoakOptions::progress_every), and with a line for each fault as it happens
/// (see [`readout::faults`]): its time since the start to the millisecond, give or take one 10 ms
/// tick, the track's state, and the fault's details. Faults during the warm-up are marked so.
pub fn run(audio: &mut Audio, options: &SoakOptions, mut progress: impl FnMut(&str)) -> SoakReport {
    const TICK: Duration = Duration::from_millis(10);
    let start = Instant::now();
    let warm_end = start + options.warm_up;
    let end = warm_end + options.duration;

    let mut script = Script::new(options.seed, options.step);
    let mut next_step = start;
    let mut next_progress = start + options.progress_every;
    let mut at_warm_up = None;
    let (mut commands, mut refused) = (0, 0);
    let mut recording = Duration::ZERO;
    let mut last_tick = start;
    let mut previous_health = audio.health();

    loop {
        let now = Instant::now();
        let status = audio.status();
        audio.update_latency_offset(status.state);
        if now > warm_end && matches!(status.state, TrackState::FirstTake | TrackState::Recording) {
            recording += now - last_tick.max(warm_end);
        }
        last_tick = now;

        if at_warm_up.is_none() && now >= warm_end {
            let health = audio.health();
            progress(&format!(
                "Warm-up done. Counting from here: {}",
                readout::health(&health)
            ));
            at_warm_up = Some(health);
        }
        let health = audio.health();
        for fault in readout::faults(&previous_health, &health) {
            let warm_up = if now < warm_end { " (warm-up)" } else { "" };
            progress(&format!(
                "{}  {:<20} {fault}{warm_up}",
                clock(now - start),
                readout::state(status.state, true)
            ));
        }
        previous_health = health;
        if now >= end || matches!(health.state, StreamState::DeviceLost(_)) {
            break;
        }
        if now >= next_step {
            let (step, wait) = script.step(status.state);
            for command in step {
                if audio.send(command) {
                    commands += 1;
                } else {
                    refused += 1;
                }
            }
            next_step = now + wait;
        }
        if now >= next_progress {
            let elapsed = (now - start).as_secs();
            progress(&format!(
                "{:3}:{:02}  {:<20} {}",
                elapsed / 60,
                elapsed % 60,
                readout::state(status.state, true),
                readout::health(&health)
            ));
            next_progress += options.progress_every;
        }
        thread::sleep(TICK);
    }

    let at_end = audio.health();
    SoakReport {
        counted: Instant::now().saturating_duration_since(warm_end),
        planned: options.duration,
        at_warm_up: at_warm_up.unwrap_or(at_end),
        at_end,
        commands,
        refused,
        recording,
    }
}

/// `"  4:12.345"`: minutes, seconds and milliseconds.
fn clock(elapsed: Duration) -> String {
    let millis = elapsed.as_millis();
    format!(
        "{:3}:{:02}.{:03}",
        millis / 60_000,
        millis / 1000 % 60,
        millis % 1000
    )
}

/// The soak's command script: a seeded random walk over the transport that keeps the track recording
/// or overdubbing much of the time, with retriggers, stops, parameter changes and the odd Clear.
#[derive(Clone, Debug)]
pub struct Script {
    rng: u64,
    step: (Duration, Duration),
}

impl Script {
    /// A script whose waits fall between `step.0` and `step.1`.
    pub fn new(seed: u64, step: (Duration, Duration)) -> Self {
        Self {
            rng: seed | 1,
            step,
        }
    }

    /// What to send for a track in `state`, and how long to wait before the next step.
    pub fn step(&mut self, state: TrackState) -> (Vec<Command>, Duration) {
        let roll = self.next_f32();
        let commands = match state {
            TrackState::Empty => vec![Command::Record],
            // Closes the take and plays the loop.
            TrackState::FirstTake => vec![Command::Record],
            TrackState::Playing => match roll {
                r if r < 0.60 => vec![Command::Record],
                r if r < 0.75 => vec![Command::Play],
                r if r < 0.85 => vec![Command::Stop],
                r if r < 0.95 => vec![self.overdub_toggle()],
                _ => vec![Command::Clear],
            },
            TrackState::Recording => match roll {
                r if r < 0.40 => vec![Command::Record],
                r if r < 0.60 => vec![Command::SetParam(ParamId::Feedback, self.next_f32())],
                r if r < 0.75 => vec![self.overdub_toggle()],
                r if r < 0.90 => vec![Command::Play],
                _ => vec![Command::Stop],
            },
            TrackState::Stopped => match roll {
                r if r < 0.5 => vec![Command::Play],
                _ => vec![Command::Record],
            },
        };
        let (shortest, longest) = self.step;
        let mut wait = shortest + (longest.saturating_sub(shortest)).mul_f32(self.next_f32());
        if state == TrackState::Empty {
            wait *= 2;
        }
        (commands, wait)
    }

    fn overdub_toggle(&mut self) -> Command {
        let on = if self.next_f32() < 0.5 { 0.0 } else { 1.0 };
        Command::SetParam(ParamId::Overdub, on)
    }

    /// A number in `0.0..1.0` (xorshift64*).
    fn next_f32(&mut self) -> f32 {
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        let bits = self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40;
        bits as f32 / (1u64 << 24) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use backend::{Direction, NullBackend, SimBackend, SimDevice, Stall};
    use std::collections::HashSet;
    use std::mem::discriminant;

    fn healthy() -> Health {
        Health {
            state: StreamState::Running,
            callbacks: 1000,
            xruns: 0,
            ring_underruns: 0,
            ring_overflows: 0,
            ring_fill_frames: 512,
            drift_ppm: 0.0,
            worst_callback_us: 500,
            budget_us: 10_000,
            faults: backend::Faults::default(),
        }
    }

    #[test]
    fn fault_times_read_as_minutes_seconds_and_milliseconds() {
        assert_eq!(clock(Duration::from_millis(252_345)), "  4:12.345");
        assert_eq!(clock(Duration::from_millis(7)), "  0:00.007");
    }

    fn report(at_warm_up: Health, at_end: Health) -> SoakReport {
        SoakReport {
            counted: Duration::from_secs(60),
            planned: Duration::from_secs(60),
            at_warm_up,
            at_end,
            commands: 50,
            refused: 0,
            recording: Duration::from_secs(30),
        }
    }

    #[test]
    fn faults_during_the_warm_up_do_not_count_but_faults_after_it_do() {
        let warm = Health {
            xruns: 2,
            ring_overflows: 5,
            ..healthy()
        };
        assert!(report(warm, warm).passed());

        let end = Health { xruns: 3, ..warm };
        assert_eq!(report(warm, end).failures(), ["1 xruns after the warm-up"]);
        let end = Health {
            ring_underruns: 1,
            ..warm
        };
        assert!(!report(warm, end).passed());
        let end = Health {
            ring_overflows: 6,
            ..warm
        };
        assert!(!report(warm, end).passed());
    }

    #[test]
    fn a_lost_device_or_a_short_run_fails() {
        let lost = Health {
            state: StreamState::DeviceLost(backend::Direction::Output),
            ..healthy()
        };
        assert!(!report(healthy(), lost).passed());
        let short = SoakReport {
            counted: Duration::from_secs(10),
            ..report(healthy(), healthy())
        };
        assert!(!short.passed());
    }

    #[test]
    fn the_script_uses_every_command_and_mostly_records() {
        let mut script = Script::new(1, (Duration::from_millis(300), Duration::from_secs(3)));
        // Follow the transport the way the engine would, roughly.
        let mut state = TrackState::Empty;
        let mut seen = HashSet::new();
        let mut recording_steps = 0;
        for _ in 0..2000 {
            let (commands, wait) = script.step(state);
            assert!(wait >= Duration::from_millis(300) && wait <= Duration::from_secs(6));
            for command in commands {
                seen.insert(discriminant(&command));
                state = match (command, state) {
                    (Command::Record, TrackState::Empty) => TrackState::FirstTake,
                    (Command::Record, TrackState::FirstTake) => TrackState::Playing,
                    (Command::Record, TrackState::Recording) => TrackState::Playing,
                    (Command::Record, _) => TrackState::Recording,
                    (Command::Play, _) => TrackState::Playing,
                    (Command::Stop, _) => TrackState::Stopped,
                    (Command::Clear, _) => TrackState::Empty,
                    (_, state) => state,
                };
            }
            if matches!(state, TrackState::FirstTake | TrackState::Recording) {
                recording_steps += 1;
            }
        }
        for command in [
            Command::Record,
            Command::Play,
            Command::Stop,
            Command::Clear,
            Command::SetParam(ParamId::Overdub, 0.0),
        ] {
            assert!(seen.contains(&discriminant(&command)), "{command:?}");
        }
        assert!(
            recording_steps > 2000 * 4 / 10,
            "recording after {recording_steps} of 2000 steps"
        );
    }

    #[test]
    fn a_short_soak_on_the_null_backend_passes() {
        // A long period, so a busy test machine does not make the null audio thread late.
        let config = Config {
            period_frames: Some(2400),
            ..Config::default()
        };
        let mut audio = Audio::start(&NullBackend::new(), &config, None).unwrap();
        let options = SoakOptions {
            duration: Duration::from_secs(2),
            warm_up: Duration::from_millis(200),
            step: (Duration::from_millis(30), Duration::from_millis(150)),
            progress_every: Duration::from_secs(1),
            ..SoakOptions::default()
        };
        let mut lines = Vec::new();
        let report = run(&mut audio, &options, |line| lines.push(line.to_owned()));
        assert!(report.passed(), "{report}");
        assert!(report.commands >= 10, "{report}");
        assert!(lines.len() >= 2, "{lines:?}");
    }

    /// A two-second soak after a short warm-up, on simulated devices with drifting clocks.
    fn sim_soak(backend: &SimBackend) -> SoakReport {
        let mut audio = Audio::start(backend, &Config::default(), None).unwrap();
        let options = SoakOptions {
            duration: Duration::from_secs(2),
            warm_up: Duration::from_millis(300),
            step: (Duration::from_millis(30), Duration::from_millis(150)),
            progress_every: Duration::from_secs(10),
            ..SoakOptions::default()
        };
        run(&mut audio, &options, |_| {})
    }

    fn drifting() -> SimBackend {
        SimBackend::new()
            .with_input(SimDevice {
                sample_rate: 44_100,
                period_frames: 441,
            })
            .with_drift_ppm(80.0)
    }

    #[test]
    fn a_soak_on_drifting_simulated_devices_passes() {
        let report = sim_soak(&drifting());
        assert!(report.passed(), "{report}");
    }

    #[test]
    fn a_soak_fails_on_an_output_dropout() {
        let backend = drifting().with_stall(Stall {
            direction: Direction::Output,
            at: Duration::from_secs(1),
            length: Duration::from_millis(60),
        });
        let report = sim_soak(&backend);
        assert_eq!(report.failures(), ["1 xruns after the warm-up"], "{report}");
    }

    #[test]
    fn a_soak_fails_when_the_input_stalls_and_the_bridge_runs_dry() {
        let backend = drifting().with_stall(Stall {
            direction: Direction::Input,
            at: Duration::from_secs(1),
            length: Duration::from_millis(60),
        });
        let report = sim_soak(&backend);
        let failures = report.failures();
        assert_eq!(failures.len(), 1, "{report}");
        assert!(failures[0].contains("ring underruns"), "{report}");
    }
}
