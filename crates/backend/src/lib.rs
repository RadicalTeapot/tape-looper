//! Audio I/O for each platform, behind one interface.
//!
//! The backend opens the audio devices, runs the audio thread and calls a process callback with planar
//! input and output buffers once per block. It knows nothing about tracks or tapes; the app passes in a
//! callback that runs the engine.
//!
//! Platforms (see `docs/SPEC.md`, "Audio I/O"):
//!
//! - **Linux:** one duplex PipeWire node built on `pw_filter`, with input and output ports processed in the
//!   same callback on the graph's clock. Fallback: the JACK API served by pipewire-jack.
//! - **Windows:** WASAPI shared mode through `cpal`, with the input and output devices chosen by the user.
//!   Input and output callbacks are joined by a lock-free ring, with an adaptive resampler on the input
//!   when the two devices run on different clocks.
//!
//! The backend also reports input and output latency, which the engine uses to place overdubs where the
//! player heard them.
