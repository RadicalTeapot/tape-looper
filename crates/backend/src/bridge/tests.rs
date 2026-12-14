//! Bridge tests on simulated clocks.
//!
//! A [`Sim`] plays an input device and an output device on one simulated timeline. Each device has its
//! own clock (the input one off by `drift_ppm`), its own block sizes, and callbacks that wake up late by
//! a random jitter, like WASAPI callbacks. Thirty simulated minutes run in seconds, which turns the
//! POC 1 exit criterion "two devices, 30 minutes without the ring running dry or overflowing" into an
//! automated test. The hardware run on real devices is still needed.

use super::*;
use crate::Health;
use std::sync::Arc;
use std::time::Duration;

/// One two-device setup to simulate.
#[derive(Clone)]
struct Scenario {
    /// Channels the engine asked for.
    channels: usize,
    /// Channels the input device delivers.
    device_channels: usize,
    input_rate: u32,
    output_rate: u32,
    /// How much faster the input clock runs than its nominal rate, in ppm (negative = slower).
    drift_ppm: f64,
    /// Input block sizes, used in turn.
    input_blocks: &'static [usize],
    /// Output block sizes, used in turn.
    output_blocks: &'static [usize],
    /// Callbacks wake up late by a random 0 to this many milliseconds.
    jitter_ms: f64,
    /// Output callbacks run this many milliseconds after the input ones' schedule would put them, to
    /// vary where pulls fall between pushes.
    output_phase_ms: f64,
}

impl Scenario {
    fn mono(drift_ppm: f64) -> Self {
        Self {
            channels: 1,
            device_channels: 1,
            input_rate: 48_000,
            output_rate: 48_000,
            drift_ppm,
            input_blocks: &[480],
            output_blocks: &[480],
            jitter_ms: 2.0,
            output_phase_ms: 0.0,
        }
    }
}

/// A small deterministic random generator (xorshift64*), so every run is the same.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What a pull produced, handed to the test after every pull.
struct Pulled<'a> {
    /// The pulled block, `frames` long in every channel.
    block: &'a Planar,
    frames: usize,
    /// Simulated time of the pull, in seconds. Output frame `i` of the block reaches the engine at
    /// `time + i / output_rate`.
    time: f64,
    bridge: &'a BridgeOutput,
}

struct Sim {
    scenario: Scenario,
    input: BridgeInput,
    output: BridgeOutput,
    monitor: Arc<Monitor>,
    rng: Rng,
    /// The input clock's true rate.
    true_input_rate: f64,
    captured: u64,
    input_block: usize,
    next_push: f64,
    pulled: u64,
    output_block: usize,
    next_pull: f64,
    push_buffer: Vec<f32>,
    pull_buffer: Planar,
    /// Wrap every push and pull in `assert_no_alloc`.
    check_alloc: bool,
    /// Input blocks pushed in this time window are lost (input device stalls).
    input_stall: Option<(f64, f64)>,
    /// Pulls due in this time window don't happen (output device stalls).
    output_stall: Option<(f64, f64)>,
    /// Sum and count of (push time − capture time of the block's middle frame), for the latency test.
    device_latency: (f64, u64),
}

impl Sim {
    fn new(scenario: Scenario) -> Self {
        let max_output_block = *scenario.output_blocks.iter().max().unwrap();
        let max_input_block = *scenario.input_blocks.iter().max().unwrap();
        let monitor = Arc::new(Monitor::new(Duration::from_millis(10)));
        let (input, output) = bridge(
            &BridgeConfig {
                channels: scenario.channels,
                input_rate: scenario.input_rate,
                output_rate: scenario.output_rate,
                max_input_block,
                max_output_block,
            },
            Arc::clone(&monitor),
        )
        .unwrap();
        let true_input_rate = f64::from(scenario.input_rate) * (1.0 + scenario.drift_ppm * 1e-6);
        let mut sim = Self {
            push_buffer: vec![0.0; max_input_block * scenario.device_channels],
            pull_buffer: Planar::new(scenario.channels, max_output_block),
            scenario,
            input,
            output,
            monitor,
            rng: Rng(0x9E37_79B9_7F4A_7C15),
            true_input_rate,
            captured: 0,
            input_block: 0,
            next_push: 0.0,
            pulled: 0,
            output_block: 0,
            next_pull: 0.0,
            check_alloc: false,
            input_stall: None,
            output_stall: None,
            device_latency: (0.0, 0),
        };
        sim.next_push = sim.push_due();
        sim.next_pull = sim.pull_due();
        sim
    }

    fn jitter(&mut self) -> f64 {
        self.rng.unit() * self.scenario.jitter_ms * 1e-3
    }

    fn push_due(&mut self) -> f64 {
        let block = self.scenario.input_blocks[self.input_block % self.scenario.input_blocks.len()];
        (self.captured + block as u64) as f64 / self.true_input_rate + self.jitter()
    }

    fn pull_due(&mut self) -> f64 {
        self.pulled as f64 / f64::from(self.scenario.output_rate)
            + self.scenario.output_phase_ms * 1e-3
            + self.jitter()
    }

    /// Runs until `until` seconds of simulated time. `signal(frame, channel)` is what the input device
    /// captures; `on_pull` sees every pulled block.
    fn run(
        &mut self,
        until: f64,
        signal: &mut impl FnMut(u64, usize) -> f32,
        on_pull: &mut impl FnMut(Pulled<'_>),
    ) {
        while self.next_push.min(self.next_pull) < until {
            if self.next_push <= self.next_pull {
                self.do_push(signal);
            } else {
                self.do_pull(on_pull);
            }
        }
    }

    fn do_push(&mut self, signal: &mut impl FnMut(u64, usize) -> f32) {
        let time = self.next_push;
        let blocks = self.scenario.input_blocks;
        let block = blocks[self.input_block % blocks.len()];
        let device_channels = self.scenario.device_channels;
        for frame in 0..block {
            for channel in 0..device_channels {
                self.push_buffer[frame * device_channels + channel] =
                    signal(self.captured + frame as u64, channel);
            }
        }
        let stalled = self
            .input_stall
            .is_some_and(|(from, to)| time >= from && time < to);
        if !stalled {
            let samples = &self.push_buffer[..block * device_channels];
            if self.check_alloc {
                let input = &mut self.input;
                assert_no_alloc::assert_no_alloc(|| input.push(samples, device_channels, time));
            } else {
                self.input.push(samples, device_channels, time);
            }
            let middle = self.captured as f64 + (block as f64 - 1.0) / 2.0;
            self.device_latency.0 += time - middle / self.true_input_rate;
            self.device_latency.1 += 1;
        }
        self.captured += block as u64;
        self.input_block += 1;
        self.next_push = self.push_due();
    }

    fn do_pull(&mut self, on_pull: &mut impl FnMut(Pulled<'_>)) {
        let time = self.next_pull;
        let blocks = self.scenario.output_blocks;
        let frames = blocks[self.output_block % blocks.len()];
        let stalled = self
            .output_stall
            .is_some_and(|(from, to)| time >= from && time < to);
        if !stalled {
            if self.check_alloc {
                let (output, buffer) = (&mut self.output, &mut self.pull_buffer);
                assert_no_alloc::assert_no_alloc(|| output.pull(buffer, frames, time));
            } else {
                self.output.pull(&mut self.pull_buffer, frames, time);
            }
            on_pull(Pulled {
                block: &self.pull_buffer,
                frames,
                time,
                bridge: &self.output,
            });
        }
        self.pulled += frames as u64;
        self.output_block += 1;
        self.next_pull = self.pull_due();
    }

    fn health(&self) -> Health {
        self.monitor.health()
    }

    fn average_device_latency(&self) -> f64 {
        self.device_latency.0 / self.device_latency.1 as f64
    }
}

/// A sine the input device captures: `amplitude` at `hz`, by the input device's own clock.
fn sine(hz: f64, amplitude: f32, input_rate: u32) -> impl FnMut(u64, usize) -> f32 {
    move |frame, _| amplitude * (TAU * hz * frame as f64 / f64::from(input_rate)).sin() as f32
}

/// Runs a scenario for `minutes` of simulated time with a sine going through, and checks the whole run:
/// no ring underruns or overflows, no clicks (no sample-to-sample jump larger than the sine itself can
/// make), and a drift estimate that has settled on the true drift.
///
/// Callback jitter makes the estimate wander randomly by about ±7 ppm (it is the correction actually
/// applied, and 7 ppm is about 0.01 cents of pitch, far below hearing). So the check is on its average
/// over the last minute, within 5 ppm; [`drift_estimate_is_exact_without_jitter`] shows it has no bias.
fn soak(scenario: Scenario, minutes: f64) {
    const HZ: f64 = 440.0;
    const AMPLITUDE: f32 = 0.5;
    let mut sim = Sim::new(scenario.clone());
    let max_step = (TAU * HZ * f64::from(AMPLITUDE) / f64::from(scenario.output_rate)) as f32 * 1.2;
    let mut previous: Option<f32> = None;
    let mut worst_step = 0.0f32;
    let settled_after = 1.0; // the first second includes priming and the resampler's start-up
    let last_minute = minutes * 60.0 - 60.0;
    let mut drift_sum = 0.0;
    let mut drift_samples = 0u32;
    sim.run(
        minutes * 60.0,
        &mut sine(HZ, AMPLITUDE, scenario.input_rate),
        &mut |pulled| {
            let samples = &pulled.block.channel(0)[..pulled.frames];
            if pulled.time >= last_minute {
                drift_sum += pulled.bridge.drift_ppm();
                drift_samples += 1;
            }
            if pulled.time < settled_after {
                return;
            }
            for &sample in samples {
                if let Some(prev) = previous {
                    worst_step = worst_step.max((sample - prev).abs());
                }
                previous = Some(sample);
            }
        },
    );

    let health = sim.health();
    assert_eq!(health.ring_underruns, 0, "ring ran dry: {health:?}");
    assert_eq!(health.ring_overflows, 0, "ring overflowed: {health:?}");
    assert!(
        worst_step <= max_step,
        "click: a jump of {worst_step} between samples (a clean sine moves at most {max_step})"
    );
    let drift_estimate = drift_sum / f64::from(drift_samples);
    assert!(
        (drift_estimate - scenario.drift_ppm).abs() < 5.0,
        "drift estimate over the last minute {drift_estimate:.2} ppm, true drift {} ppm",
        scenario.drift_ppm
    );
}

// Exit criterion 2 on simulated clocks: 30 minutes without the ring running dry or overflowing.

#[test]
fn same_clock_runs_30_minutes_clean() {
    soak(Scenario::mono(0.0), 30.0);
}

#[test]
fn input_50_ppm_fast_runs_30_minutes_clean() {
    soak(Scenario::mono(50.0), 30.0);
}

#[test]
fn input_50_ppm_slow_runs_30_minutes_clean() {
    soak(Scenario::mono(-50.0), 30.0);
}

#[test]
fn input_200_ppm_fast_with_uneven_blocks_runs_30_minutes_clean() {
    soak(
        Scenario {
            input_blocks: &[480, 470, 490],
            output_blocks: &[480, 448, 512, 480],
            ..Scenario::mono(200.0)
        },
        30.0,
    );
}

#[test]
fn input_at_44_1_khz_200_ppm_slow_into_48_khz_runs_30_minutes_clean() {
    soak(
        Scenario {
            input_rate: 44_100,
            input_blocks: &[441],
            output_blocks: &[480, 512, 448],
            ..Scenario::mono(-200.0)
        },
        30.0,
    );
}

#[test]
fn drift_estimate_settles_within_a_minute() {
    let mut sim = Sim::new(Scenario::mono(200.0));
    let mut estimate_at_60_s = None;
    sim.run(61.0, &mut |_, _| 0.0, &mut |pulled| {
        if pulled.time >= 60.0 && estimate_at_60_s.is_none() {
            estimate_at_60_s = Some(pulled.bridge.drift_ppm());
        }
    });
    let estimate = estimate_at_60_s.unwrap();
    assert!(
        (estimate - 200.0).abs() < 10.0,
        "estimate after 60 s: {estimate:.1} ppm, true drift 200 ppm"
    );
    assert_eq!(sim.health().ring_underruns, 0);
}

#[test]
fn drift_estimate_is_exact_without_jitter() {
    let mut sim = Sim::new(Scenario {
        jitter_ms: 0.0,
        ..Scenario::mono(-50.0)
    });
    sim.run(120.0, &mut |_, _| 0.0, &mut |_| {});
    let estimate = sim.output.drift_ppm();
    assert!(
        (estimate + 50.0).abs() < 0.5,
        "estimate {estimate:.3} ppm, true drift -50 ppm"
    );
}

/// Exit criterion 3 depends on the reported latency being right: an impulse goes through the bridge,
/// and the delay it actually takes must match the latency the bridge reports (plus the input device's
/// own part, which the WASAPI backend adds) within 1 ms.
fn latency_is_reported_within_1_ms(scenario: Scenario) {
    let input_rate = scenario.input_rate;
    let output_rate = f64::from(scenario.output_rate);
    let spacing = u64::from(input_rate) * 3 / 4 + 37; // an impulse every ~0.75 s, at shifting phases
    let mut sim = Sim::new(scenario);
    let true_input_rate = sim.true_input_rate;

    // Engine time and value of every output frame, and the latency the bridge reported at each pull.
    let mut times = Vec::new();
    let mut values = Vec::new();
    let mut reported = Vec::new();
    sim.run(
        20.0,
        &mut |frame, _| {
            if frame % spacing == spacing / 2 {
                1.0
            } else {
                0.0
            }
        },
        &mut |pulled| {
            for (i, &value) in pulled.block.channel(0)[..pulled.frames].iter().enumerate() {
                times.push(pulled.time + i as f64 / output_rate);
                values.push(value);
            }
            reported.push((pulled.time, pulled.bridge.latency_frames() / output_rate));
        },
    );
    let device_part = sim.average_device_latency();

    let mut checked = 0;
    for k in 0.. {
        let frame = k * spacing + spacing / 2;
        let captured_at = frame as f64 / true_input_rate;
        if captured_at < 3.0 {
            continue; // let the controller settle
        }
        if captured_at > 19.0 {
            break;
        }
        let window = times.partition_point(|&t| t < captured_at)
            ..times.partition_point(|&t| t < captured_at + 0.2);
        let peak = window
            .max_by(|&a, &b| values[a].abs().total_cmp(&values[b].abs()))
            .unwrap();
        let measured = times[peak] - captured_at;
        let bridge_part = reported[reported.partition_point(|&(t, _)| t <= captured_at) - 1].1;
        let expected = device_part + bridge_part;
        assert!(
            (measured - expected).abs() < 1e-3,
            "impulse at {captured_at:.3} s: took {:.3} ms, reported {:.3} ms",
            measured * 1e3,
            expected * 1e3
        );
        checked += 1;
    }
    assert!(checked >= 15);
}

#[test]
fn reported_latency_matches_an_impulse_on_one_clock() {
    latency_is_reported_within_1_ms(Scenario {
        jitter_ms: 0.0,
        ..Scenario::mono(0.0)
    });
}

#[test]
fn reported_latency_matches_an_impulse_across_drifting_clocks() {
    latency_is_reported_within_1_ms(Scenario {
        jitter_ms: 0.0,
        input_rate: 44_100,
        input_blocks: &[441],
        output_blocks: &[480, 512, 448],
        ..Scenario::mono(150.0)
    });
}

/// The bridge starts at its target fill whatever the phase between the two callbacks, so the input
/// latency holds still from the start and the drift estimate stays near zero on one clock. Priming on
/// the raw fill left the controller up to half a block off target, and it took about ten seconds to
/// pull that in, moving the latency by up to 3 ms and winding the drift estimate up to 250 ppm. With
/// jitter, the latency still wanders by a few frames around a fixed level.
#[test]
fn the_latency_holds_still_from_the_start_at_any_phase() {
    for (phase_ms, jitter_ms) in [
        (0.0, 0.0),
        (3.0, 0.0),
        (6.0, 0.0),
        (9.0, 0.0),
        (1.5, 2.0),
        (4.5, 2.0),
        (7.5, 2.0),
    ] {
        let mut sim = Sim::new(Scenario {
            jitter_ms,
            output_phase_ms: phase_ms,
            ..Scenario::mono(0.0)
        });
        let (mut lowest, mut highest) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut worst_drift = 0.0f64;
        sim.run(10.0, &mut |_, _| 0.0, &mut |pulled| {
            if pulled.time >= 1.0 {
                let latency = pulled.bridge.latency_frames();
                lowest = lowest.min(latency);
                highest = highest.max(latency);
                worst_drift = worst_drift.max(pulled.bridge.drift_ppm().abs());
            }
        });
        assert!(
            highest - lowest <= 24.0,
            "phase {phase_ms} ms: latency moved from {lowest:.0} to {highest:.0} frames"
        );
        assert!(
            worst_drift < 20.0,
            "phase {phase_ms} ms: drift estimate reached {worst_drift:.0} ppm on one clock"
        );
        assert_eq!(sim.health().ring_underruns, 0, "phase {phase_ms} ms");
    }
}

/// Feeds a constant on every device channel and returns what each bridge channel carries once settled.
fn settled_levels(device_channels: usize, channels: usize, levels: [f32; 4]) -> Vec<f32> {
    let mut sim = Sim::new(Scenario {
        channels,
        device_channels,
        ..Scenario::mono(0.0)
    });
    let mut last = Vec::new();
    sim.run(1.0, &mut |_, channel| levels[channel], &mut |pulled| {
        last = (0..channels)
            .map(|c| pulled.block.channel(c)[pulled.frames - 1])
            .collect();
    });
    last
}

fn assert_levels(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    for (a, e) in actual.iter().zip(expected) {
        assert!(
            (a - e).abs() < 1e-3,
            "got {actual:?}, expected {expected:?}"
        );
    }
}

#[test]
fn mono_device_feeds_every_channel() {
    assert_levels(&settled_levels(1, 2, [0.25, 0.0, 0.0, 0.0]), &[0.25, 0.25]);
}

#[test]
fn extra_device_channels_are_ignored() {
    assert_levels(&settled_levels(4, 2, [0.1, 0.2, 0.3, 0.4]), &[0.1, 0.2]);
}

#[test]
fn missing_device_channels_are_silent() {
    assert_levels(
        &settled_levels(2, 3, [0.1, 0.2, 0.0, 0.0]),
        &[0.1, 0.2, 0.0],
    );
}

#[test]
fn input_stall_counts_an_underrun_then_recovers() {
    let mut sim = Sim::new(Scenario::mono(50.0));
    sim.input_stall = Some((5.0, 5.2));
    let mut signal = sine(440.0, 0.5, 48_000);
    sim.run(6.0, &mut signal, &mut |_| {});
    let underruns = sim.health().ring_underruns;
    assert!(underruns >= 1, "the stall should be counted");
    // The ring ran dry well into the 200 ms stall, once its cushion of more than a block was gone.
    let faults = sim.health().faults;
    assert!(faults.last_underrun_short_frames > 0, "{faults:?}");
    let age = faults.last_underrun_input_age_us;
    assert!((10_000..200_000).contains(&age), "{faults:?}");

    let mut loud_at_end = false;
    sim.run(20.0, &mut signal, &mut |pulled| {
        loud_at_end = pulled.block.channel(0)[..pulled.frames]
            .iter()
            .any(|s| s.abs() > 0.4);
    });
    assert_eq!(
        sim.health().ring_underruns,
        underruns,
        "no more underruns after recovery"
    );
    assert!(loud_at_end, "input plays again after recovery");
}

#[test]
fn output_stall_counts_an_overflow_then_recovers() {
    let mut sim = Sim::new(Scenario::mono(-50.0));
    sim.output_stall = Some((5.0, 5.5));
    sim.run(6.0, &mut |_, _| 0.0, &mut |_| {});
    let overflows = sim.health().ring_overflows;
    assert!(overflows >= 1, "the stall should be counted");

    sim.run(20.0, &mut |_, _| 0.0, &mut |_| {});
    let health = sim.health();
    assert_eq!(
        health.ring_overflows, overflows,
        "no more overflows after recovery"
    );
    assert_eq!(health.ring_underruns, 0);
    let target = sim.output.target_fill() as f64;
    let fill = f64::from(health.ring_fill_frames);
    assert!(
        (fill - target).abs() <= 1000.0,
        "fill {fill} should be back near the target {target}"
    );
}

#[test]
fn push_and_pull_never_allocate() {
    let mut sim = Sim::new(Scenario {
        channels: 2,
        device_channels: 2,
        input_blocks: &[480, 470],
        output_blocks: &[480, 448],
        ..Scenario::mono(100.0)
    });
    sim.check_alloc = true;
    // Covers priming, steady state, an underrun with re-priming, and a resync after an overflow.
    sim.input_stall = Some((1.0, 1.1));
    sim.output_stall = Some((2.0, 2.5));
    sim.run(4.0, &mut sine(440.0, 0.5, 48_000), &mut |_| {});
    let health = sim.health();
    assert!(health.ring_underruns >= 1 && health.ring_overflows >= 1);
}
