# Tape Looper

A multi-track tape looper for Windows and Linux. Each track is a strip of tape with its own length,
speed, reverse and loop points, mixed on one screen and shaped on its own.

- Spec: [`docs/SPEC.md`](docs/SPEC.md) (copy of the [live spec doc](https://claude.ai/artifact/1eZTanCenHVmkvq3BdsD1F))
- Notes for coding sessions: [`CLAUDE.md`](CLAUDE.md)
- Status: project set up; POC 1 (audio plumbing) is next.

## Build

Needs Rust (stable, installed through rustup). On Windows, the MSVC build tools are also needed.

```
cargo build
cargo test
cargo run -p app
```

## Layout

```
crates/
  engine/    tracks, tapes, voices, parameters, DSP (no I/O)
  backend/   PipeWire (Linux) and WASAPI (Windows) audio I/O
  session/   session files, WAV import/export, offline render
  app/       egui UI, settings, worker thread, wiring
docs/
  SPEC.md
```
