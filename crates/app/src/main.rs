//! Tape Looper desktop app: egui screens (Mixer, Track, Settings), the worker thread, and the wiring
//! between the UI, the engine and the audio backend.
//!
//! Nothing is wired yet; POC 1 (audio plumbing) is the next step. See `docs/SPEC.md`.

fn main() {
    println!(
        "Tape Looper {}: project skeleton. POC 1 (audio plumbing) is next.",
        env!("CARGO_PKG_VERSION")
    );
}
