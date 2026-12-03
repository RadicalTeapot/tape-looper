//! The tape engine: tracks, tapes, voices, parameters and all DSP.
//!
//! This crate has no I/O, no UI and no platform code. It is driven by a single call per audio block,
//! `Engine::process(inputs, outputs, frames)`, made from the audio thread by whichever backend is running,
//! or from an offline renderer when exporting. Because of that, everything here is testable without audio
//! hardware.
//!
//! Responsibilities (see `docs/SPEC.md`, "Core concepts" and "Architecture and tech stack"):
//!
//! - **Tracks and tapes.** Each track owns a tape made of fixed-size chunks handed over by the worker thread,
//!   so recording never allocates on the audio thread.
//! - **Voices.** Each track reads through a small pool of voices. The MVP uses two: every playhead jump
//!   (loop wrap, retrigger, moved loop point) is an equal-power crossfade between them.
//! - **Tape-style speed.** Varispeed read and write (0.25x to 4x, plus reverse) with interpolation and slew.
//! - **Parameters.** Every per-track control lives in the track's parameter table (id, range, unit, slew),
//!   so the UI, sessions and later MIDI, OSC and CV all drive the same values.
//! - **Commands and state.** The UI sends commands through a lock-free queue; the engine publishes playheads,
//!   meters and waveform peaks through atomics.
//! - **Per-track outputs.** Each track's stereo signal is rendered before the master sum.
//!
//! Real-time rule: nothing in the audio path allocates, locks, logs or touches files.
