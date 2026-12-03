//! Sessions, files and offline rendering.
//!
//! - **Sessions:** a session is a folder holding `session.json` (every setting) and one WAV file per tape.
//! - **WAV:** import onto a track, export of a track (raw tape or rendered cycles) and of the mix
//!   (a chosen number of seconds), as 24-bit PCM or 32-bit float at the session sample rate.
//! - **Offline render:** runs the same engine code as live playback, so exports sound exactly like what played.
//!
//! This crate runs on the worker thread, never on the audio thread.
