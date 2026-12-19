# Multi-track Tape Looper — Spec

> Exported from the [spec doc](https://claude.ai/artifact/1eZTanCenHVmkvq3BdsD1F) on 2026-12-03. The doc is the source of truth and holds the diagrams; refresh this copy when it changes.

## Overview

A desktop tape looper for Windows and Linux: any number of independent tape loops, each with its own length, speed and loop points, mixed on one screen and shaped on its own screen.

It is an instrument for sketching and performing, not a DAW. You record from a live input onto tape tracks, overdub, slow a tape down or speed it up like a varispeed deck, trim and crossfade the loop, mix, and export to WAV. There is no timeline, no plugin hosting and no tempo grid.

**Design principles**

1. **Tape first.** Speed and pitch are one control. Half speed is an octave down and twice as long, for playback and for recording.
2. **Tracks are independent.** Each loop has its own length and phase, so loops of different lengths drift against each other. Syncing to another track is opt-in, later.
3. **Never glitch.** Loop wraps, loop-point changes, retriggers and speed changes are click-free. Nothing on the audio thread allocates, locks or touches the disk.
4. **One glance.** Everything that is playing is visible on the mixer screen; a track's detail is one click away.
5. **Quiet interface.** Paper and ink, with one accent colour reserved for what is live: recording, playheads, active values.

**Platforms:** Linux through PipeWire (the app is its own node with input and output ports) and Windows through WASAPI (input and output devices picked from the system list). macOS is out of scope for now.

## Core concepts

A track is a strip of tape: a buffer whose length is set by its first take, read and written by a playhead that moves at the track's speed.

| Term | Meaning |
| --- | --- |
| Tape | A track's audio buffer at the session sample rate, mono or stereo. Its length is fixed when the first take ends. |
| Playhead | The read/write position. It moves `speed` tape frames per output frame. |
| Loop region | The stretch of tape between the start and end points that plays and repeats. |
| Take | One recording or overdub pass. |
| Session | All tracks with their settings and tapes, saved together. |

### Track states

*[Diagram: track states · 5 states, 8 transitions. See the spec doc for the drawing.]*

Stop never discards tape; only Clear does.

- The first take sets the length. Record starts it; pressing Record or Play again closes it and the loop plays at once.
- Record on a track that already has tape **overdubs** when Overdub is on and **replaces** in place (same length) when it is off. To record a new length, Clear first.
- Play always starts from the start point. Play all restarts every track at its start point together, which gives a shared downbeat.

### Tape speed

- One control, 0.25× to 4× (two octaves down, two up), shown both as × and as semitones (0.5× = −12 st).
- **Reverse** toggle: the tape runs backwards at the same speed, for playback and recording. Flipping it glides through zero over the inertia time, like a deck changing direction. In reverse, Play starts from the end point and the loop wraps from the start back to the end.
- Speed applies to recording too: a take recorded at 0.5× plays an octave up at 1×.
- Changes glide over an inertia time (default 100 ms, 0–2 s) instead of jumping. That avoids clicks and sounds like a tape motor.
- Reading and writing between samples uses cubic (Hermite) interpolation in the MVP; band-limited resampling is a later quality mode.

### Overdub

- Overdub mixes the input into the tape as it passes: new tape = old tape × feedback + input. Feedback runs 0–100% (default 100%); below 100%, older layers fade a little on every pass.
- Writes follow the playhead, so they land inside the loop region and at the track's speed.
- The write position is shifted back by the round-trip latency, so a layer lands where you heard it (see Audio I/O).

### Loop region and crossfade

- Per track: start and end points (shown as % and seconds, stored in frames), crossfade time (0–500 ms, default 20 ms) and loop mode (Loop or One-shot).
- **One rule for every jump.** Each track has two read voices. Any jump of the playhead (loop wrap, retrigger, a start or end point moved past the playhead) starts the idle voice at the new position and crossfades the two with an equal-power curve. Nothing else in the engine may move a playhead.
- At the wrap, the outgoing voice reads on past the end point. The first take records one crossfade time of extra tail past the loop end so that material exists, and the loop length stays exactly what you played. Where there is no tail, the fade starts early instead.
- During a crossfade, overdub writes go to both voices' positions, weighted by their fade gains, so new layers cross the seam smoothly.
- The region stays at least two crossfade times long; the UI clamps the points.

### Mix

- Per track: volume (−∞ to +6 dB), pan (equal-power; balance for stereo tapes), mute, solo and a level meter.
- Per-track input: the input channel or pair to record from, and a monitor toggle.
- Master: volume, meter and a soft clipper so a stacked mix doesn't clip.

### Export and sessions

- **Track, raw:** the whole tape as stored, at 1×.
- **Track, rendered:** the loop region as it sounds (speed, crossfade, volume) for N cycles. One cycle with the seam baked in gives a seamless loop file.
- **Mix:** an offline render of all tracks for a chosen length, in seconds. With independent lengths the whole pattern may only repeat after hours, so the length is the user's call.
- Files are WAV at the session sample rate, 24-bit PCM or 32-bit float. Offline renders run the same engine code as live playback.
- A session saves as a folder: `session.json` with every setting, plus one WAV per tape.

## Screens and look & feel

Three screens (Mixer, Track, Settings) in the paper-and-ink style of the reference screenshots, with orange reserved for anything live.

### Mixer screen (home)

*[Diagram: mixer screen wireframe · header and three track rows. See the spec doc for the drawing.]*

A wireframe, not a final design: the shaded band is the loop region, the accent line is the playhead, and a recording track draws its take in accent.

- One full-width row per track; the list scrolls past about ten rows.
- Each row: number (accent) and name; a bar waveform of the whole tape showing the loop region and a moving playhead; transport glyphs; speed readout (× and st); volume and pan as small arc knobs; mute and solo; a level meter.
- Clicking a track's name or waveform opens its Track screen. Transport glyphs work in place.
- Header: session name, Play all, Stop all, add track, export, theme, settings, and the master volume and meter at the right.
- The selected row carries an accent marker, and keyboard transport acts on it.

### Track screen (one per track)

Laid out like the reference screenshots:

- **Title block** (top left): track number in accent, name in heavy type, and a status line beneath (OVERDUB OFF, elapsed / total, RECORDING).
- **Reels:** two reels joined by the tape path. They turn at the track's actual speed, stop when it stops, and the tape path turns accent while recording. The accent dot marks the head.
- **Transport:** play, stop, record, clear; the active one is underlined in accent.
- **Icon rail:** theme, input, files (import and export), back to the mixer.
- **Detail waveform** (top right): the stretch around the playhead, zoomed, with the crossfade seam marked.
- **Parameter pages** (the dashes show the page): Loop (start, end, crossfade, loop mode), Tape (speed, reverse, inertia, feedback, overdub on/off), Mix (volume, pan, input, monitor).
- **Tape strip** (bottom): the whole tape as bars, with start and end handles to drag; played part in ink, the rest in grey, playhead in accent. While recording, the growing take is drawn in accent over a time ruler.

The reference's separate PITCH knob does not carry over: in tape mode, pitch is a readout of speed, not its own control.

### Settings

- Audio on Windows: input device, output device, sample rate, buffer size.
- Audio on Linux: node name, number of input and output ports, auto-connect on start.
- Latency offset in ms, prefilled from what the backend reports.
- Theme (light, dark, follow system), default crossfade, default session folder.

### Visual language

Light colours are sampled from the reference screenshots; dark values are a proposal.

| Role | Light | Dark | Used for |
| --- | --- | --- | --- |
| Paper | #F1EFE9 | #161615 | Background |
| Ink | #1C1C1C | #F1EFE9 | Titles, glyphs, played waveform, knob pointers |
| Accent | #FF5000 | #FF5000 | Recording, playheads, active values, track numbers |
| Line | #CECBC4 | #3A3936 | Knob tracks, unplayed waveform, dividers |
| Quiet text | #9E9A91 | #8A867E | Labels, rulers, secondary readouts |
| Faint | #E8E6E0 | #242422 | Inactive page dashes, hover fills |

- **Type:** one bundled sans so both OSes look the same. Heavy weight for titles, bold for values, small uppercase labels with wide letter spacing, tabular figures for every number.
- **Knobs:** a 270° arc in the line colour, the value arc in accent with round caps, a short ink pointer, the value above the label. Drag vertically; double-click resets.
- **Waveforms:** vertical bars with gaps, mirrored about the centre line. Played in ink, unplayed in line grey, recording in accent, playhead a 3 px accent line.
- **Motion:** only reels, playheads and meters move. Screens switch with a plain cut.
- **Dark theme:** paper and ink swap and the greys darken; the accent stays the same.

## Audio I/O

On Linux the app is one PipeWire node that handles input and output in a single callback; on Windows it opens the chosen WASAPI input and output devices and bridges them with a drift-corrected buffer.

### Linux: PipeWire node

- One duplex DSP node on PipeWire's filter API (`pw_filter`). Input and output ports are processed in the same callback on the graph's clock, so there is no drift to correct.
- Default ports `in_L`, `in_R`, `out_L`, `out_R` (32-bit float). Port counts are configurable in Settings.
- The node name defaults to "Tape Looper". It shows up in qpwgraph, Helvum or Carla like any other app and can be patched freely there.
- Optional auto-connect at start: inputs from the default source, outputs to the default sink.
- The node asks for a quantum (for example 256 frames at 48 kHz, about 5.3 ms) and follows the graph's sample rate. Tapes saved at another rate are resampled on load.
- Rust: the safe `pipewire` crate does not wrap `pw_filter` yet ([open issue](https://gitlab.freedesktop.org/pipewire/pipewire-rs/-/issues/29)), so plan a small unsafe module over `pipewire-sys`. Fallback: the JACK API, which PipeWire also serves (pipewire-jack) and which gives the same one-node, one-callback shape.

### Windows: WASAPI devices

- Settings lists every input and every output device (WASAPI shared mode). The user picks one of each, plus sample rate and buffer size where the device allows. Choices are remembered by device ID, falling back to the system defaults.
- Input and output are separate streams with separate callbacks. The input callback pushes into a lock-free ring buffer; the engine runs in the output callback and pulls its input from the ring.
- **Output buffer:** callbacks come once per shared-mode period (usually 10 ms), but the output buffer holds 20 ms by default. With a single period, a callback that Windows wakes a few milliseconds late (a driver stall, such as Wi-Fi or ACPI on a laptop) is a dropout. The extra period costs 10 ms of output latency; `output_buffer_ms` in the config file changes it.
- **Same device for both:** one clock, so a small fixed cushion in the ring is enough.
- **Different devices:** two clocks, typically tens of ppm apart. At 50 ppm and 48 kHz the ring gains or loses 2.4 frames a second, so a 512-frame margin runs out in about 3.5 minutes. The fix is an adaptive resampler on the input whose ratio is steered by how full the ring is.
- If a device disappears (a USB interface unplugged), tapes stay intact, the UI shows the loss, and audio restarts once the device or a replacement is chosen.
- WASAPI exclusive mode and ASIO are later options for lower latency.

### Latency compensation (both platforms)

- When you overdub, you play against sound that left the engine one output latency ago, and your playing reaches the engine one input latency later. So the engine writes input that far behind the playhead: offset = output latency + input latency, converted to tape frames at the current speed.
- The default offset comes from what the backend reports; Settings adds a manual trim in ms. Automatic loopback measurement (play a click, listen for it) comes later.
- If the offset is wrong by some amount, every overdub lands that much late, which smears rhythmic layers.

## Architecture and tech stack

Rust, with a backend-agnostic engine crate, egui for the custom-drawn UI, and three threads that never wait on each other.

### Threads and messages

*[Diagram: threads and queues · 3 threads, backend, files. See the spec doc for the drawing.]*

The UI and the worker can stall without the audio stalling: they only ever hand the engine ready-made things through queues.

- **Audio thread** (owned by the backend) runs `Engine::process(inputs, outputs)` and owns every track and tape. It never allocates, locks, logs or does I/O; debug builds enforce this with `assert_no_alloc`.
- **UI thread** (egui) draws at display rate and sends commands. It reads engine state but never touches a tape.
- **Worker thread** keeps a pool of empty tape chunks topped up, frees buffers the engine retires, reads and writes files, and renders exports.

### Key decisions

- **Chunked tapes.** A tape is a list of fixed-size chunks (say 1 s each) rather than one buffer. Recording grows by taking a ready chunk from the pool: no allocation, no copying, no length limit.
- **Snapshots by small copies.** To save or export a track that may be playing, the engine copies a bounded slice of tape per callback into buffers the worker supplies, and the worker writes the file. The same mechanism later gives copy-on-write undo.
- **One engine, two clocks.** The same `Engine` runs inside the live backend and in offline render. Exports sound exactly like playback, and the engine is testable without audio hardware.
- **Smoothing everywhere.** Every value the UI changes (speed, volume, pan, loop points) reaches the DSP through a slew or the two-voice crossfade, never as a step.
- **Prior art:** norns' [softcut](https://monome.org/docs/norns/softcut/) is the closest existing design: per-voice rate, loop start and end, fade time, record and pre (feedback) levels, rate slew, crossfaded heads with interpolated writes. Read it before writing the engine. Its code lives in the [norns repository](https://github.com/monome/norns/tree/dev/crone), so check the licence before borrowing any of it.

### Room for the long-term vision

The MVP ships none of these, but its structure leaves room for them, so each arrives as a feature rather than a rewrite.

- **One parameter table per track.** Every per-track control (speed, reverse, start, end, crossfade, feedback, volume, pan, and later gene size, slide and morph) is a parameter with an id, range, unit and slew. The UI, session files, MIDI, OSC and CV all read and write through that table, so a new control surface is a mapping, not new plumbing.
- **Modulation at audio rate.** A parameter's value is its base value (set by the UI, MIDI or OSC) plus an optional modulation signal the engine reads per sample. CV arrives as extra input channels from a DC-coupled audio interface, or as extra PipeWire ports, so the engine sees it as one more input buffer.
- **Control adapters outside the engine.** MIDI and OSC run on their own thread and send parameter changes through the command queue. Only CV, being audio, enters inside the callback.
- **A voice pool, not a voice pair.** Each track reads through a small pool of voices. The MVP uses two (the crossfade rule); Morphagene-style micro-looping uses more, each playing a short window of the loop and overlapping the next like grains.
- **Nested regions.** Tape, then splices (markers that divide the tape), then the loop region, then a gene window inside it. The MVP uses only the loop region, but the data model holds the others as optional layers.
- **Per-track outputs from day one.** The engine renders each track's stereo signal before summing the master. The MVP plays only the master, but the plugin build's one output per track and per-track PipeWire ports then need no engine change.

### Crates

| Crate | Holds |
| --- | --- |
| `engine` | Tracks, tapes, voices, commands, DSP. No I/O, no UI. |
| `backend` | PipeWire (Linux) and WASAPI (Windows) behind one trait. |
| `session` | Session JSON, WAV import and export, offline render. |
| `app` | egui screens, settings, wiring. |
| `control` | MIDI and OSC adapters that turn messages into parameter changes (after the MVP). |

### Libraries

| Concern | Choice | Notes |
| --- | --- | --- |
| Language | Rust | No GC pauses, strong audio crates, one codebase. C++ with JUCE is the mature alternative, but it reaches PipeWire through JACK or ALSA rather than as a native node, and its open-source licence is copyleft. |
| GUI | egui (eframe) | Immediate mode with a painter API, so knobs, bar waveforms and reels are plain drawing code. Alternatives: iced, Slint, vizia. |
| Linux audio | `pw_filter` via `pipewire-sys` | One duplex node. Fallback: the `jack` crate on pipewire-jack. [cpal](https://docs.rs/crate/cpal/latest) 0.18 now has a PipeWire host too, but it opens input and output as separate streams. |
| Windows audio | cpal (WASAPI host) | Device lists and shared-mode streams; cpal's ASIO feature is there for later. |
| Drift resampler | rubato | Resampler whose ratio can be adjusted on the fly. |
| Lock-free queues | rtrb | Wait-free single-producer, single-consumer rings. |
| WAV | hound | 24-bit and 32-bit float read and write. |
| Sessions | serde, serde_json |  |
| File dialogs | rfd | Native open and save dialogs. |

### Testing

The code won't be reviewed line by line, so these checks are the acceptance gate: every POC and MVP exit criterion becomes an automated test wherever it can, and each crate's public interface is documented so the architecture can be reviewed without reading the code.

- **Golden renders:** scripted command sequences rendered offline and compared with stored output.
- **Click detector:** fails on any sample-to-sample jump above a threshold during wraps, point moves and speed sweeps.
- **Soak test:** an hour of randomised commands while recording and overdubbing, watching for xruns and memory growth.

## POC

Two short spikes that retire the risky parts before any UI polish: first the audio plumbing on both OSes, then the tape engine.

### POC 1: Plumbing

Goal: audio in, audio out, one loop, on both OSes.

- Linux: a `pw_filter` node with 2 inputs and 2 outputs, visible and patchable in qpwgraph.
- Windows: input and output picked from a device list; WASAPI streams joined by a ring buffer with drift correction.
- One track: record, loop and overdub at 1× into a fixed 60 s buffer.
- Latency offset taken from the backend, trimmable in a config file.
- UI: a few plain egui buttons and a text readout.

Exit criteria:

- [x] 30 minutes without xruns at a 256-frame quantum (Linux) and the default shared-mode period (Windows)

    Linux: passed on 15 Dec 2026. 30 minutes at 256 frames and 48 kHz, 0 xruns, on one device (Studio 68c in and out) and on two (laptop mic in, Studio 68c out). The node also showed up and was patched in the graph as expected.

    Windows: passed on 18 Dec 2026. 30 minutes at the default 10 ms shared-mode period (480 frames) and 48 kHz, 0 xruns, on one device (Studio 68c in and out), with Wi-Fi off and a 20 ms output buffer, now the Windows default. With a one-period buffer the same laptop had 2 xruns in 30 minutes with Wi-Fi off and 20 with it on: callbacks woken 2 to 3 ms late by driver stalls (Wi-Fi, ACPI and the kernel, per LatencyMon).

- [x] Windows with two different devices: 30 minutes without the ring running dry or overflowing

    Passed on 18 Dec 2026. 30 minutes with Studio 68c in and the laptop's Realtek speakers out, 20 ms output buffer: 0 xruns, 0 ring underruns or overflows, drift steady near −175 ppm. One output callback came 7.1 ms late and the buffer absorbed it.
- [ ] A click overdubbed against an existing click lands within 1 ms of it after latency compensation

    Linux: passed on 15 Dec 2026 through a cable from Studio 68c output 1 to input 1. The click landed 1 frame (0.02 ms) from the original with a +2.1 ms trim; PipeWire's reported latency misses the interface's own delay, so the trim is needed. The `--wire` check inside PipeWire also passes.

### POC 2: Tape engine

Goal: prove the DSP model and the engine-to-UI pipeline.

- Up to 16 tracks added and removed at runtime, each with its own length, on chunked tapes from the worker pool.
- Varispeed read and write with cubic interpolation, 0.25× to 4×, with slew, plus the reverse toggle.
- Loop start, end and crossfade using the two-voice rule; One-shot mode.
- Volume and pan per track, master out.
- Every per-track control set through the parameter table, including one driven at audio rate from an input channel, to prove the modulation path early.
- One rough egui screen: a bar waveform and moving playhead per track drawn from engine peaks, plus one arc knob drawn with the painter, to prove the visual language is cheap to build.
- Raw WAV export of one track.

Exit criteria:

- [ ] Sweeping speed across the full range and dragging loop points while playing passes the click detector
- [ ] A take recorded at 0.5× plays an octave up at 1× (checked with a test tone)
- [ ] 16 tracks at mixed speeds use under a quarter of the audio callback's time budget
- [ ] One track records for 10 minutes without a dropout
- [ ] The UI holds 60 fps with 16 waveforms while one track records

## MVP

Everything in the brief, in the final look, solid enough for a real session on both OSes. Items marked *added* are not in the brief but are needed for it to be usable day to day.

**Tracks and transport**

- [ ] Add, remove, rename and reorder tracks; no fixed limit (16 is the target for live use)
- [ ] Per track: play, stop, record, clear; Play all and Stop all
- [ ] First take sets the length; Record on a full track overdubs or replaces (Overdub toggle), with feedback 0–100%
- [ ] Per-track input channel or pair, and input monitoring

**Tape**

- [ ] Speed 0.25× to 4×, shown as × and semitones, with inertia and a Reverse toggle; applies to recording and playback
- [ ] Start and end points, crossfade 0–500 ms, Loop or One-shot

**Mix**

- [ ] Volume, pan, mute, solo and meter per track; master volume, meter and soft clip

**Export and sessions**

- [ ] Export a track as raw tape or as N rendered cycles
- [ ] Export the mix for N seconds
- [ ] WAV, 24-bit PCM or 32-bit float
- [ ] Save and open sessions (*added*)

**Screens**

- [ ] Mixer, Track and Settings screens as described above
- [ ] Light and dark themes, plus follow-system
- [ ] Keyboard shortcuts for transport on the selected track (*added*)

**Audio**

- [ ] PipeWire node with configurable ports and optional auto-connect
- [ ] Windows device pickers, sample rate and buffer size, drift correction, recovery from device loss
- [ ] Latency compensation with a reported default and a manual trim

**Shipping**

- [ ] Windows portable zip and Linux AppImage; installers later

Done when a 30-minute session with 8 tracks runs on each OS with no dropouts, clicks or crashes, and saving, reopening and exporting reproduce what was playing.

## Nice-to-haves

Three tiers after the MVP: tier 1 is small and high-value, tier 2 adds musical depth, tier 3 holds the bigger bets.

| Tier | Feature | Notes |
| --- | --- | --- |
| 1 | Undo and redo per take | Copy-on-write tape chunks make it cheap |
| 1 | Threshold-triggered recording | Arm, then start on the first sound above a level, as in the reference's mic screen |
| 1 | Tape-stop and tape-start gestures | Motor spin-down and spin-up over a set time; builds on Reverse and inertia |
| 1 | Import a WAV onto a track | Same tape format as a session |
| 1 | Record the master output live to WAV | Captures a performance, not only a render |
| 1 | MIDI control | Transport and every per-track parameter mapped to notes and CCs |
| 1 | Automatic latency measurement | Loopback click |
| 1 | Remember PipeWire links between sessions |  |
| 2 | Sync options | Length as a multiple or fraction of a reference track; record on another track's wrap; MIDI clock |
| 2 | Tape character per track | Saturation, wow and flutter, hiss, a high cut that deepens with each overdub generation |
| 2 | Ping-pong loops, zero-crossing snap, scrubbing |  |
| 2 | Scenes | Store and recall every track setting |
| 2 | OSC and CV control, and monome grid/arc support | CV through a DC-coupled audio interface; grid and arc through serialosc |
| 3 | Pitch independent of speed | Granular or time-stretch mode; the reference's separate PITCH knob |
| 3 | Band-limited (sinc) resampling | An HQ mode for clean highs at 2× to 4× |
| 3 | WASAPI exclusive and ASIO; plain JACK or ALSA on Linux | Lower latency; systems without PipeWire |
| 3 | macOS | CoreAudio backend |
| 3 | Plugin build (CLAP, VST3) | Runs inside a DAW, with a setting for one output per track (up to 16) so filtering and reverb happen in the DAW |
| 3 | Flatpak packaging and crash recovery | Recovery from autosaved tapes |
| 3 | Morphagene-style micro-looping per track | Gene size, slide and morph (overlapping grains) inside the loop, plus splices; every control open to MIDI, OSC and CV |

## Risks, assumptions and open questions

The two biggest risks are Windows clock drift and loop seams; both are retired in the POC, before the real UI is built.

| Risk | Effect | Mitigation | Retired in |
| --- | --- | --- | --- |
| Clock drift between two Windows devices | A glitch every few minutes | Adaptive input resampler steered by ring fill | POC 1 |
| Wrong latency offset | Overdubs land late | Backend-reported default, manual trim, loopback measurement later | POC 1 |
| No safe Rust wrapper for `pw_filter` | Unsafe FFI to maintain | Keep it to one small module; JACK API fallback | POC 1 |
| Clicks at jumps and speed changes | Unusable musically | Two-voice crossfade, slews, click-detector tests | POC 2 |
| Aliasing at high speeds | Harsh highs at 2× to 4× | Cubic in the MVP, sinc HQ mode later | POC 2 |
| Memory with long tapes | Out of memory | Chunked tapes; show memory use (about 23 MB per stereo minute at 48 kHz, 32-bit) | POC 2 |
| UI cost of many waveforms | Laggy UI | Peaks precomputed, only visible rows drawn | POC 2 |

**Assumptions in this spec**

- Tracks free-run with independent lengths; there is no global tempo.
- Record on a track that has tape keeps its length; Clear is the way to a new length.
- Speed applies to recording as well as playback.
- A tape is mono or stereo depending on the input it was recorded from.
- Session save and open, and keyboard shortcuts, belong in the MVP.
- Rust and egui.
