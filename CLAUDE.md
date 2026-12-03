# Tape Looper: notes for coding sessions

A multi-track tape looper for Windows (WASAPI) and Linux (PipeWire), written in Rust with an egui UI.
The full spec is in `docs/SPEC.md`. The live, editable spec is the doc at
https://claude.ai/artifact/1eZTanCenHVmkvq3BdsD1F, and it wins if the two disagree.

## How Mathias works on this project

- Mathias decides the architecture and the project structure. He does not read the code line by line.
- Before changing the architecture (crate boundaries, threads, queues, the engine API, dependencies between
  crates, new third-party crates), explain the change in plain language and get his OK first.
- Automated tests are the acceptance gate. Every exit criterion in the POC and MVP sections of the spec becomes
  an automated test wherever it can. If one can only be checked by ear or on hardware, say so and describe the
  manual check.
- Every public item in every crate has a rustdoc comment. `cargo doc --no-deps --open` is how the architecture
  gets reviewed, so keep crate-level docs current when responsibilities move.

## Current phase

POC 1: Plumbing (see the spec). Audio in, audio out, one track that records, loops and overdubs at 1x,
on both OSes. Then POC 2: Tape engine.

## Crates and the dependency rule

| Crate | Holds | May depend on |
| --- | --- | --- |
| `engine` | Tracks, tapes, voices, parameters, commands, DSP. No I/O, no UI, no platform code. | nothing in this workspace |
| `backend` | PipeWire (Linux) and WASAPI (Windows) behind one interface. Knows nothing about tapes. | nothing in this workspace |
| `session` | Session JSON, WAV import and export, offline render. | `engine` |
| `app` | egui screens, settings, the worker thread, wiring everything together. | all of the above |

Planned after the MVP: `control` (MIDI and OSC adapters that turn messages into parameter changes).

`backend` hands the app a process callback with planar input and output buffers; `app` calls
`Engine::process` inside it. Keep that seam: the engine must stay runnable offline and in tests without audio
hardware.

## Real-time rules (audio thread)

- Never allocate, lock, log, or touch files or the network inside the audio callback. Debug builds enforce
  this with `assert_no_alloc`.
- The UI and worker talk to the engine only through lock-free queues (`rtrb`) and atomics.
- Every parameter change reaches the DSP through a slew or the voice crossfade, never as a step.
- Only the voice mechanism moves a playhead. Every jump (loop wrap, retrigger, moved loop point) is a
  crossfade between voices.
- Every per-track control goes through the track's parameter table, so MIDI, OSC and CV can drive it later.

## Platforms

- Windows code (WASAPI through `cpal`) is built and run on Windows.
- Linux code (`pw_filter` through `pipewire-sys`) is built and run on a Linux desktop with PipeWire.
- Platform code sits behind `#[cfg(target_os = "...")]` in `backend` only.
- `engine` and `session` tests run on any OS.

## Commands

```
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo doc --no-deps --open
```
