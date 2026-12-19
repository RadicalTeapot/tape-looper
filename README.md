# Tape Looper

A multi-track tape looper for Windows and Linux. Each track is a strip of tape with its own length,
speed, reverse and loop points, mixed on one screen and shaped on its own.

- Spec: [`docs/SPEC.md`](docs/SPEC.md) (copy of the [live spec doc](https://claude.ai/artifact/1eZTanCenHVmkvq3BdsD1F))
- Notes for coding sessions: [`CLAUDE.md`](CLAUDE.md)
- Status: POC 1 (audio plumbing). One track records, loops and overdubs, on Windows (WASAPI) and on
  Linux (a PipeWire node). The 30-minute soaks pass on both OSes; the click check through a cable is
  still to do on Windows.

## Build

Needs Rust (stable, installed through rustup). On Windows, the MSVC build tools are also needed. On
Linux, the PipeWire headers and libclang (Fedora: `pipewire-devel clang-devel`; Debian and Ubuntu:
`libpipewire-0.3-dev libclang-dev`). On an immutable desktop (Silverblue, Kinoite, Bazzite), build in a
distrobox that has them; the node it runs still joins the desktop's PipeWire graph.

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

Every command takes `--input ID` and `--output ID` (for this run only), `--connect` (Linux, below),
`--null` (no audio device) and
`--config PATH`. Through cargo: `cargo run -p app -- soak --minutes 30`.

`--sim` runs on two simulated devices instead: separate clocks, joined by a simulated cable from the
output back to the input, through the same drift-correcting bridge as WASAPI. `--sim-drift-ppm N` sets
how far the input clock runs from the output's, and `--sim-cable-ms N` gives the cable a delay no
timestamp shows (like a real interface's converters), so `loopback-test --sim --sim-cable-ms 3` shows
an overdub landing 3 ms late and suggests the trim. No audio device is opened.

On Windows, `tape-looper devices` also lists every output as an input named `<output> (loopback)`, which
captures what that output plays. `loopback-test --input loopback:<output ID> --output <output ID>` then
needs no cable and plays an inaudible click (-54 dBFS). It checks that the overdub lands where the
measured round trip puts it, through real WASAPI streams. That round trip runs through the Windows mixer
rather than the device's converters, so the trim it finds is never saved: calibrating the trim still
needs a cable from an output to an input.

On Linux there are no devices to pick: the app is one PipeWire node, "Tape Looper", with ports `in_L`,
`in_R`, `out_L` and `out_R`. Patch them in qpwgraph, Helvum or Carla, or with `pw-link`, for example
`pw-link "<source node>:capture_FL" "Tape Looper:in_L"` (`pw-link -o` and `pw-link -i` list the ports).
Or let the app link them itself at start, inputs from the default source and outputs to the default
sink: `--connect` for one run, `"auto_connect": true` in the config file, or the checkbox in the
window's settings. Unpatched, the node still runs, on PipeWire's dummy driver. It asks for a 256-frame
quantum (`period_frames` in the config file changes it) and follows the graph's sample rate.

`loopback-test --wire` links the node's outputs to its own inputs inside PipeWire, so it needs no cable
and plays nothing. The click comes back exactly one graph cycle later (5.3 ms at 256 frames), a delay no
port reports, so like Windows loopback capture it checks that the overdub lands where the measured round
trip puts it and never saves the trim.

The tests that need a running PipeWire are ignored by default:
`cargo test -p backend pipewire -- --ignored --test-threads 1` (needs `pw-link`, from `pipewire-utils`;
one test links a silent node to the default devices) and
`cargo test -p app wire_inside -- --ignored` (the loopback test over the wire).

Settings live in `%LOCALAPPDATA%\Tape Looper\config.json` (Windows) or `~/.config/tape-looper/config.json`
(Linux): input and output device IDs, sample rate, period, output buffer (Windows, `output_buffer_ms`,
20 ms by default), auto-connect (Linux), and the latency trim in milliseconds.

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
