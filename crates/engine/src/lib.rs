//! The tape engine: tracks, tapes, voices, parameters and all DSP.
//!
//! This crate has no I/O, no UI and no platform code. It is driven by a single call per audio block,
//! [`Engine::process`], made from the audio thread by whichever backend is running, or from an
//! offline renderer when exporting. Because of that, everything here is testable without audio
//! hardware.
//!
//! # Using it
//!
//! [`Engine::new`] allocates everything up front and returns the engine (which moves to the audio
//! thread) and a [`Remote`] (which stays with the UI). The UI sends [`Command`]s through the remote's
//! lock-free queue and reads a [`TrackStatus`] that the engine publishes through atomics. Neither
//! side ever waits for the other.
//!
//! # What POC 1 has
//!
//! One track that records, loops and overdubs at 1x onto a fixed-length stereo tape (60 s by
//! default), following the spec's rules from the start:
//!
//! - The first take sets the loop length and records one crossfade time of tail past the end.
//! - **Voices.** Every playhead jump (loop wrap, retrigger, start from silence) is an equal-power
//!   crossfade between two voices, and nothing else moves a playhead.
//! - **Overdub or replace,** with feedback, punched in and out with ramps, and written one latency
//!   offset behind the playhead so a layer lands where it was heard.
//! - **Parameters.** Per-track controls live in the parameter table ([`ParamId`], [`ParamSpec`]) and
//!   reach the DSP through a slew, never as a step.
//!
//! The track's own docs (`track.rs`) walk through the record and playback rules in detail.
//!
//! # What comes later (POC 2 and the MVP)
//!
//! Any number of tracks on chunked tapes from the worker's pool, varispeed and reverse with cubic
//! interpolation, loop points and One-shot mode, volume and pan, per-track outputs before the master
//! sum, and modulation at audio rate.
//!
//! Real-time rule: nothing in the audio path allocates, locks, logs or touches files.

mod command;
mod param;
mod track;
mod voice;

#[cfg(test)]
mod tests;

pub use command::{Command, Remote, TrackState, TrackStatus};
pub use param::{ParamId, ParamSpec, Unit};

use std::sync::Arc;

use rtrb::Consumer;

use command::Shared;
use track::{CHANNELS, Track};

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

/// How to build an [`Engine`].
#[derive(Clone, Debug, PartialEq)]
pub struct EngineConfig {
    /// Frames per second of the audio the engine runs at.
    pub sample_rate: u32,
    /// The largest block [`Engine::process`] will be handed.
    pub max_block_frames: usize,
    /// Longest loop the tape holds, in seconds. The first take closes on its own when it gets there.
    pub tape_seconds: f32,
    /// Crossfade time at loop wraps, starts and stops, and the punch ramp, in milliseconds.
    pub crossfade_ms: f32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            max_block_frames: 1024,
            tape_seconds: 60.0,
            crossfade_ms: 20.0,
        }
    }
}

/// The audio side: owns the track and its tape and renders one block per [`process`](Self::process)
/// call. Lives on the audio thread.
pub struct Engine {
    track: Track,
    commands: Consumer<Command>,
    shared: Arc<Shared>,
    max_block_frames: usize,
}

impl Engine {
    /// Allocates the engine with its tape and the [`Remote`] that controls it. Call off the audio
    /// thread: a 60 s stereo tape at 48 kHz is 23 MB.
    ///
    /// Out-of-range settings are clamped rather than refused: the crossfade is at least one frame,
    /// and the tape holds at least two crossfades.
    pub fn new(config: EngineConfig) -> (Engine, Remote) {
        let rate = config.sample_rate.max(1) as f32;
        let frames = |seconds: f32| {
            let frames = seconds * rate;
            if frames.is_finite() && frames > 0.0 {
                frames.round() as usize
            } else {
                0
            }
        };
        let track = Track::new(
            rate,
            frames(config.tape_seconds),
            frames(config.crossfade_ms * 1e-3).max(1),
        );
        let (commands, shared, remote) = command::channel();
        let engine = Engine {
            track,
            commands,
            shared,
            max_block_frames: config.max_block_frames,
        };
        (engine, remote)
    }

    /// Renders one block. `inputs` and `outputs` are planar, one slice per channel, all the same
    /// length (at most [`EngineConfig::max_block_frames`]).
    ///
    /// Inputs: the first two channels are recorded; a single input channel is recorded to both tape
    /// channels; none records silence. Outputs: the track's stereo signal goes to the first two
    /// channels (a single output channel gets the average); further channels are silent.
    ///
    /// Queued commands take effect at the start of the block. Never allocates, locks or blocks.
    pub fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]]) {
        while let Ok(command) = self.commands.pop() {
            self.track.command(command);
        }

        let frames = inputs
            .iter()
            .map(|c| c.len())
            .chain(outputs.iter().map(|c| c.len()))
            .min()
            .unwrap_or(0);
        debug_assert!(frames <= self.max_block_frames, "block of {frames} frames");

        let mut input_peak = 0.0f32;
        let mut output_peak = 0.0f32;
        for n in 0..frames {
            let input: [f32; CHANNELS] = match inputs {
                [] => [0.0; CHANNELS],
                [mono] => [mono[n]; CHANNELS],
                [left, right, ..] => [left[n], right[n]],
            };
            input_peak = input.iter().fold(input_peak, |peak, s| peak.max(s.abs()));
            let output = self.track.frame(input);
            output_peak = output.iter().fold(output_peak, |peak, s| peak.max(s.abs()));
            match outputs {
                [] => {}
                [mono] => mono[n] = 0.5 * (output[0] + output[1]),
                [left, right, ..] => {
                    left[n] = output[0];
                    right[n] = output[1];
                }
            }
        }
        for extra in outputs.iter_mut().skip(CHANNELS) {
            extra.fill(0.0);
        }

        self.shared.publish(
            self.track.state(),
            self.track.playhead(),
            self.track.length(),
            input_peak,
            output_peak,
        );
    }
}
