# Tape Looper

A multi-track tape looper for Windows and Linux. Each track is a strip of tape with its own length,
speed, reverse and loop points, mixed on one screen and shaped on its own.

- Spec: [`docs/SPEC.md`](docs/SPEC.md) (copy of the [live spec doc](https://claude.ai/artifact/1eZTanCenHVmkvq3BdsD1F))
- Notes for coding sessions: [`CLAUDE.md`](CLAUDE.md)
- Status: POC 1 (audio plumbing) on Windows: one track records, loops and overdubs; hardware checks
  pending. The Linux PipeWire backend is next.

## Build

Needs Rust (stable, installed through rustup). On Windows, the MSVC build tools are also needed.

```
cargo build
cargo test
cargo run -p app
```

## Run

```
tape-looper                      open the window (transport buttons, readout, device pickers)
tape-looper devices              list audio devices and their IDs
tape-looper soak --minutes 30    run under random record/overdub commands; fail on any dropout
tape-looper loopback-test        with a cable from output to input: measure the round trip and
                                 check an overdubbed click lands within 1 ms (--save stores the trim)
```

Every command takes `--input ID` and `--output ID` (for this run only), `--null` (no audio device) and
`--config PATH`. Through cargo: `cargo run -p app -- soak --minutes 30`.

Settings live in `%LOCALAPPDATA%\Tape Looper\config.json` (Windows) or `~/.config/tape-looper/config.json`
(Linux): input and output device IDs, sample rate, period, and the latency trim in milliseconds.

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
