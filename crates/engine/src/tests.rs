//! Behaviour tests for the one-track engine, driven through the public API like the app drives it
//! (commands, then blocks), with a peek at the tape where the tape is what's being checked.

use std::time::Instant;

use super::*;

const RATE: u32 = 48_000;
/// 20 ms at 48 kHz: the crossfade, the punch ramp and the tail.
const FADE: usize = 960;

struct Rig {
    engine: Engine,
    remote: Remote,
}

impl Rig {
    fn new(tape_seconds: f32) -> Self {
        let (engine, remote) = Engine::new(EngineConfig {
            sample_rate: RATE,
            max_block_frames: 1024,
            tape_seconds,
            crossfade_ms: 20.0,
        });
        Self { engine, remote }
    }

    fn send(&mut self, command: Command) {
        self.remote.send(command).unwrap();
    }

    /// Feeds `input` to both input channels in blocks of `block` frames; returns the left output.
    fn run_in_blocks(&mut self, input: &[f32], block: usize) -> Vec<f32> {
        let mut left = vec![0.0; input.len()];
        let mut right = vec![0.0; block];
        for (chunk, out) in input.chunks(block).zip(left.chunks_mut(block)) {
            let right = &mut right[..chunk.len()];
            self.engine.process(&[chunk, chunk], &mut [out, right]);
        }
        left
    }

    fn run(&mut self, input: &[f32]) -> Vec<f32> {
        self.run_in_blocks(input, 480)
    }

    fn silence(&mut self, frames: usize) -> Vec<f32> {
        self.run(&vec![0.0; frames])
    }

    /// Records `take` as the first take and closes it with Play.
    fn record_first_take(&mut self, take: &[f32]) {
        self.send(Command::Record);
        self.run(take);
        self.send(Command::Play);
    }

    fn tape(&self) -> &[f32] {
        self.engine.track.tape(0)
    }

    fn status(&self) -> TrackStatus {
        self.remote.status()
    }
}

/// White noise in -0.5..0.5, the same every time.
fn noise(frames: usize, seed: u64) -> Vec<f32> {
    let mut state = seed.max(1);
    (0..frames)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        })
        .collect()
}

/// A sine wave from global frame `start`, so consecutive calls continue the same wave.
fn sine(freq: f32, amplitude: f32, start: usize, frames: usize) -> Vec<f32> {
    (start..start + frames)
        .map(|n| amplitude * (std::f32::consts::TAU * freq * n as f32 / RATE as f32).sin())
        .collect()
}

/// The largest jump between neighbouring samples: the click detector.
fn max_step(signal: &[f32]) -> f32 {
    signal
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// The largest step a sine of this frequency and amplitude makes on its own.
fn natural_step(freq: f32, amplitude: f32) -> f32 {
    amplitude * std::f32::consts::TAU * freq / RATE as f32
}

#[test]
fn the_first_take_sets_the_exact_length() {
    let mut rig = Rig::new(2.0);
    rig.send(Command::Record);
    // Uneven blocks, as a backend may hand them over.
    let take = noise(10_037, 1);
    let mut done = 0;
    for &block in [480, 128, 37, 1, 1024].iter().cycle() {
        if done == take.len() {
            break;
        }
        let end = (done + block).min(take.len());
        rig.run_in_blocks(&take[done..end], 1024);
        done = end;
    }
    assert_eq!(rig.status().state, TrackState::FirstTake);
    assert_eq!(rig.status().length_frames, 10_037);
    rig.send(Command::Play);
    rig.silence(1);
    let status = rig.status();
    assert_eq!(status.state, TrackState::Playing);
    assert_eq!(status.length_frames, 10_037);
}

#[test]
fn the_loop_plays_back_what_was_recorded() {
    let mut rig = Rig::new(2.0);
    let take = noise(20_000, 2);
    rig.record_first_take(&take);
    let out = rig.silence(3 * take.len());
    for (k, &sample) in out.iter().enumerate() {
        let i = k % take.len();
        // The first FADE frames of each pass are a fade-in or the seam crossfade.
        if i >= FADE {
            assert!(
                (sample - take[i]).abs() < 1e-6,
                "pass {} frame {i}: {sample} instead of {}",
                k / take.len(),
                take[i]
            );
        }
    }
    // The fade-in at the start of the first pass rises from silence.
    assert!(out[0].abs() < 1e-6);
}

#[test]
fn the_loop_seam_and_start_and_stop_are_click_free() {
    let mut rig = Rig::new(2.0);
    // 30 027 frames ends a quarter cycle off a whole number of 440 Hz cycles, so the seam has a jump
    // of almost the full amplitude to hide.
    let length = 30_027;
    rig.record_first_take(&sine(440.0, 0.5, 0, length));
    let mut out = rig.run(&sine(440.0, 0.5, length, 4 * length));
    rig.send(Command::Stop);
    out.extend(rig.silence(2 * FADE));
    rig.send(Command::Play);
    out.extend(rig.silence(2 * length));

    let limit = 2.0 * natural_step(440.0, 0.5);
    assert!(
        max_step(&out) < limit,
        "step {} (limit {limit})",
        max_step(&out)
    );
    assert!(out.iter().fold(0.0f32, |m, s| m.max(s.abs())) > 0.45);
    // Without the crossfade the seam would jump by up to the full swing.
    let raw_seam = (rig.tape()[0] - rig.tape()[length - 1]).abs();
    assert!(raw_seam > 0.45, "the test needs a real seam to hide");
}

fn punch_across_the_seam(overdub: bool) -> Vec<f32> {
    let mut rig = Rig::new(2.0);
    let length = 24_000;
    rig.send(Command::SetLatencyOffset { frames: 1234 });
    if !overdub {
        rig.send(Command::SetParam(ParamId::Overdub, 0.0));
    }
    rig.record_first_take(&sine(220.0, 0.3, 0, length));
    // The tail continues the bed, then silence until the punch.
    let mut out = rig.run(&sine(220.0, 0.3, length, FADE));
    let punch_in_at = length * 8 / 10;
    out.extend(rig.silence(punch_in_at - FADE));
    rig.send(Command::Record);
    // The punch crosses the loop seam.
    out.extend(rig.run(&sine(330.0, 0.3, 0, length / 2)));
    assert_eq!(rig.status().state, TrackState::Recording);
    rig.send(Command::Record);
    out.extend(rig.silence(3 * length));
    assert_eq!(rig.status().state, TrackState::Playing);
    out
}

#[test]
fn punching_in_and_out_across_the_seam_is_click_free_in_overdub_and_replace() {
    let limit = 2.0 * (natural_step(220.0, 0.3) + natural_step(330.0, 0.3));
    for overdub in [true, false] {
        let out = punch_across_the_seam(overdub);
        assert!(
            max_step(&out) < limit,
            "overdub {overdub}: step {} (limit {limit})",
            max_step(&out)
        );
    }
}

/// Records a DC take, then punches one pass of `input` in mid-loop, and returns the rig.
fn one_pass_over_dc(take_level: f32, input: f32, setup: &[Command]) -> Rig {
    let mut rig = Rig::new(2.0);
    for &command in setup {
        rig.send(command);
    }
    let length = 20_000;
    rig.record_first_take(&vec![take_level; length]);
    rig.run(&vec![take_level; FADE]);
    rig.silence(100);
    rig.send(Command::Record);
    rig.run(&vec![input; length - 3 * FADE]);
    rig.send(Command::Record);
    rig.silence(2 * FADE);
    rig
}

/// Tape positions written once at the full record level by [`one_pass_over_dc`].
fn fully_written(rig: &Rig) -> &[f32] {
    &rig.tape()[3 * FADE..20_000 - 3 * FADE]
}

#[test]
fn overdub_adds_the_input_to_the_tape() {
    let rig = one_pass_over_dc(0.25, 0.25, &[]);
    assert!(fully_written(&rig).iter().all(|&s| (s - 0.5).abs() < 1e-6));
}

#[test]
fn replace_overwrites_the_tape() {
    let rig = one_pass_over_dc(0.25, 0.1, &[Command::SetParam(ParamId::Overdub, 0.0)]);
    assert!(fully_written(&rig).iter().all(|&s| (s - 0.1).abs() < 1e-6));
}

#[test]
fn feedback_fades_the_older_layers_on_each_pass() {
    let rig = one_pass_over_dc(0.5, 0.0, &[Command::SetParam(ParamId::Feedback, 0.5)]);
    assert!(fully_written(&rig).iter().all(|&s| (s - 0.25).abs() < 1e-6));
}

#[test]
fn the_first_take_closes_on_its_own_at_the_tape_limit() {
    let mut rig = Rig::new(0.5);
    rig.send(Command::Record);
    rig.run(&noise(30_000, 3));
    let status = rig.status();
    assert_eq!(status.state, TrackState::Playing);
    assert_eq!(status.length_frames, 24_000);
}

#[test]
fn a_very_short_first_take_records_on_to_two_crossfades() {
    let mut rig = Rig::new(2.0);
    rig.send(Command::Record);
    rig.run(&noise(100, 4));
    rig.send(Command::Play);
    rig.run(&noise(3 * FADE, 5));
    assert_eq!(rig.status().length_frames, 2 * FADE);
    assert_eq!(rig.status().state, TrackState::Playing);
}

#[test]
fn stop_then_play_starts_again_from_the_top() {
    let mut rig = Rig::new(2.0);
    let take = noise(20_000, 6);
    rig.record_first_take(&take);
    rig.silence(7_000);
    rig.send(Command::Stop);
    let fading = rig.silence(2 * FADE);
    assert_eq!(rig.status().state, TrackState::Stopped);
    assert!(
        fading[FADE..].iter().all(|&s| s == 0.0),
        "silent after the fade"
    );

    rig.send(Command::Play);
    let out = rig.silence(take.len());
    assert_eq!(rig.status().state, TrackState::Playing);
    for i in FADE..take.len() {
        assert!((out[i] - take[i]).abs() < 1e-6, "frame {i}");
    }
}

#[test]
fn stop_closes_a_first_take_without_playing_it() {
    let mut rig = Rig::new(2.0);
    rig.send(Command::Record);
    rig.run(&noise(5_000, 7));
    rig.send(Command::Stop);
    let out = rig.run(&noise(2_000, 8));
    assert_eq!(rig.status().state, TrackState::Stopped);
    assert_eq!(rig.status().length_frames, 5_000);
    assert!(out.iter().all(|&s| s == 0.0));
}

#[test]
fn clear_empties_the_track_and_the_next_record_starts_a_new_take() {
    let mut rig = Rig::new(2.0);
    rig.record_first_take(&noise(20_000, 9));
    rig.silence(5_000);
    rig.send(Command::Clear);
    let out = rig.silence(2 * FADE);
    let status = rig.status();
    assert_eq!(status.state, TrackState::Empty);
    assert_eq!(status.length_frames, 0);
    assert!(out[FADE..].iter().all(|&s| s == 0.0));
    rig.send(Command::Play);
    rig.silence(10);
    assert_eq!(
        rig.status().state,
        TrackState::Empty,
        "Play on an empty track"
    );

    rig.record_first_take(&noise(7_000, 10));
    rig.silence(1);
    assert_eq!(rig.status().length_frames, 7_000);
}

/// Simulates a cable from the output back to the input with `delay` frames of round-trip latency:
/// runs `frames` frames whose input is the output from `delay` frames earlier.
fn loopback(rig: &mut Rig, history: &mut Vec<f32>, delay: usize, frames: usize) {
    let block = 480;
    assert!(delay >= block, "each block's input must already be known");
    let end = history.len() + frames;
    while history.len() < end {
        let start = history.len();
        let n = block.min(end - start);
        let input: Vec<f32> = (start..start + n)
            .map(|i| i.checked_sub(delay).map_or(0.0, |j| history[j]))
            .collect();
        history.extend(rig.run_in_blocks(&input, block));
    }
}

/// Records a click at `click`, then overdubs the loop's own output through a simulated cable of
/// `delay` frames for one pass, with the latency offset set to `delay`. Returns the rig.
fn overdub_through_a_cable(click: usize, delay: usize) -> Rig {
    let mut rig = Rig::new(2.0);
    let length = 48_000;
    let mut take = vec![0.0; length];
    take[click] = 1.0;
    rig.send(Command::SetLatencyOffset {
        frames: delay as u32,
    });
    rig.record_first_take(&take);
    let mut history = Vec::new();
    // Punch in once the first pass's echoes have come back, so exactly one pass is overdubbed.
    loopback(&mut rig, &mut history, delay, 3000);
    rig.send(Command::Record);
    loopback(&mut rig, &mut history, delay, length + 2000);
    rig.send(Command::Record);
    loopback(&mut rig, &mut history, delay, 2 * FADE);
    rig
}

#[test]
fn an_overdubbed_click_lands_on_the_original_after_latency_compensation() {
    let delay = 1234; // about 26 ms of round trip
    // Mid-loop; just before the end (it comes back after the read head has wrapped); and inside the
    // seam crossfade, where it plays quietly and is written to both sides of the seam.
    for click in [12_345, 48_000 - 600, 300] {
        let rig = overdub_through_a_cable(click, delay);
        let tape = &rig.tape()[..48_000];
        let loudest = (0..tape.len())
            .max_by(|&a, &b| tape[a].abs().total_cmp(&tape[b].abs()))
            .unwrap();
        // Spec exit criterion: within 1 ms (48 frames). The model is exact.
        assert_eq!(loudest, click, "click at {click}");
        assert!(tape[click] > 1.2, "the click was overdubbed onto itself");
        assert!(
            tape[(click + delay) % 48_000].abs() < 1e-3,
            "nothing landed late"
        );
    }
}

#[test]
fn an_overdub_inside_the_seam_is_written_to_both_sides_of_it() {
    let rig = overdub_through_a_cable(300, 1234);
    let gain_in = (300.0 / FADE as f32 * std::f32::consts::FRAC_PI_2).sin();
    let gain_out = (300.0 / FADE as f32 * std::f32::consts::FRAC_PI_2).cos();
    // The click played through the incoming voice at `gain_in`, came back, and was written with the
    // same weights the read used: at the start, and into the tail behind the end.
    assert!((rig.tape()[300] - (1.0 + gain_in * gain_in)).abs() < 1e-4);
    assert!((rig.tape()[48_000 + 300] - gain_in * gain_out).abs() < 1e-4);
}

#[test]
fn a_mono_input_is_recorded_to_both_channels_and_extra_outputs_are_silent() {
    let (mut engine, mut remote) = Engine::new(EngineConfig::default());
    let input = noise(4_000, 11);
    remote.send(Command::Record).unwrap();
    let mut outs = vec![vec![1.0f32; 400]; 4];
    for chunk in input.chunks(400) {
        let mut refs: Vec<&mut [f32]> = outs.iter_mut().map(|o| &mut o[..]).collect();
        engine.process(&[chunk], &mut refs);
    }
    assert_eq!(&engine.track.tape(0)[..4_000], &input[..]);
    assert_eq!(&engine.track.tape(1)[..4_000], &input[..]);
    assert!(outs[2].iter().chain(&outs[3]).all(|&s| s == 0.0));
    assert!(remote.status().input_peak > 0.4);
}

#[test]
fn status_peaks_reset_on_each_read() {
    let mut rig = Rig::new(2.0);
    rig.record_first_take(&vec![0.5; 4_000]);
    rig.silence(2_000);
    assert!((rig.status().output_peak - 0.5).abs() < 1e-6);
    assert_eq!(rig.status().output_peak, 0.0);
}

#[test]
fn the_command_queue_gives_commands_back_when_full() {
    let (_engine, mut remote) = Engine::new(EngineConfig::default());
    let refused = (0..1000)
        .filter(|_| remote.send(Command::Play).is_err())
        .count();
    assert!(refused > 0 && refused < 1000);
}

#[test]
fn processing_never_allocates() {
    let mut rig = Rig::new(2.0);
    let input = noise(2_000, 12);
    let mut left = vec![0.0; 480];
    let mut right = vec![0.0; 480];
    let commands = [
        Command::Record,
        Command::Play,
        Command::Record,
        Command::SetParam(ParamId::Feedback, 0.3),
        Command::SetParam(ParamId::Overdub, 0.0),
        Command::SetLatencyOffset { frames: 700 },
        Command::Record,
        Command::Stop,
        Command::Play,
        Command::Clear,
        Command::Record,
    ];
    for command in commands {
        rig.send(command);
        assert_no_alloc::assert_no_alloc(|| {
            for chunk in input.chunks(480) {
                let n = chunk.len();
                rig.engine
                    .process(&[chunk, chunk], &mut [&mut left[..n], &mut right[..n]]);
            }
        });
    }
}

#[test]
fn one_overdubbing_track_uses_under_a_tenth_of_a_480_frame_block() {
    let mut rig = Rig::new(10.0);
    rig.record_first_take(&noise(48_000, 13));
    rig.send(Command::SetLatencyOffset { frames: 1500 });
    rig.send(Command::Record);
    let input = noise(480, 14);
    let mut left = vec![0.0; 480];
    let mut right = vec![0.0; 480];
    let blocks = 2_000;
    let started = Instant::now();
    for _ in 0..blocks {
        rig.engine
            .process(&[&input, &input], &mut [&mut left, &mut right]);
    }
    let per_block = started.elapsed() / blocks;
    // A 480-frame block lasts 10 ms at 48 kHz.
    assert!(per_block.as_secs_f64() < 0.001, "{per_block:?} per block");
}
