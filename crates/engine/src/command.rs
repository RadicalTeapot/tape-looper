//! How the UI talks to the engine: commands in through a lock-free queue, status out through atomics.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};

use rtrb::{Consumer, Producer, RingBuffer};

use crate::param::ParamId;

/// Commands queued before the engine's next block. More than a UI sends in a few seconds.
const QUEUE_CAPACITY: usize = 256;

/// Something the UI asks of the track. Commands take effect at the start of the next audio block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    /// On an empty track, starts the first take; during it, closes it and plays the loop. On a track
    /// with tape, punches in (overdub or replace, see [`ParamId::Overdub`]), starting playback from
    /// the top if stopped; while recording, punches out and keeps playing.
    Record,
    /// Plays from the start point (also while playing: a retrigger). Closes a first take; while
    /// recording, punches out and keeps playing. Does nothing on an empty track.
    Play,
    /// Fades out and stops. Closes a first take without playing it. Never discards tape.
    Stop,
    /// Fades out and empties the track; the next Record starts a new first take.
    Clear,
    /// Sets a parameter; the value is clamped to its range and slewed (see [`ParamId::spec`]).
    SetParam(ParamId, f32),
    /// Sets how far behind the playhead overdubs are written: output latency plus input latency, in
    /// frames at the engine's sample rate.
    SetLatencyOffset {
        /// The offset in frames.
        frames: u32,
    },
}

/// What a track is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TrackState {
    /// No tape. Record starts the first take.
    Empty,
    /// Recording the first take, which sets the loop length.
    FirstTake,
    /// Playing the loop.
    Playing,
    /// Playing the loop and recording onto it (overdub or replace).
    Recording,
    /// Has tape, not playing.
    Stopped,
}

impl TrackState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::FirstTake,
            2 => Self::Playing,
            3 => Self::Recording,
            4 => Self::Stopped,
            _ => Self::Empty,
        }
    }
}

/// A snapshot of the track for the UI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackStatus {
    /// What the track is doing.
    pub state: TrackState,
    /// Playhead in frames from the start of the tape; during the first take, the frames recorded.
    pub playhead_frames: usize,
    /// Loop length in frames; during the first take, the frames recorded so far.
    pub length_frames: usize,
    /// Loudest input sample (absolute) since the previous status read.
    pub input_peak: f32,
    /// Loudest output sample (absolute) since the previous status read.
    pub output_peak: f32,
}

/// The atomics the engine publishes into.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    state: AtomicU8,
    playhead: AtomicUsize,
    length: AtomicUsize,
    input_peak: AtomicU32,
    output_peak: AtomicU32,
}

impl Shared {
    /// Publishes the state after a block. Peaks accumulate until read.
    pub(crate) fn publish(
        &self,
        state: TrackState,
        playhead: usize,
        length: usize,
        input_peak: f32,
        output_peak: f32,
    ) {
        self.state.store(state as u8, Ordering::Relaxed);
        self.playhead.store(playhead, Ordering::Relaxed);
        self.length.store(length, Ordering::Relaxed);
        // Non-negative floats order like their bit patterns, so an integer max is a float max.
        self.input_peak
            .fetch_max(input_peak.abs().to_bits(), Ordering::Relaxed);
        self.output_peak
            .fetch_max(output_peak.abs().to_bits(), Ordering::Relaxed);
    }
}

/// The UI's handle on the engine: sends commands and reads status. Never blocks.
pub struct Remote {
    commands: Producer<Command>,
    shared: Arc<Shared>,
}

impl Remote {
    /// Queues a command. Gives it back if the queue is full (the engine isn't running, or the UI
    /// sent hundreds of commands within one block).
    pub fn send(&mut self, command: Command) -> Result<(), Command> {
        self.commands
            .push(command)
            .map_err(|rtrb::PushError::Full(c)| c)
    }

    /// The track's latest state. Reading resets the peaks, so each read reports the loudest samples
    /// since the one before.
    pub fn status(&self) -> TrackStatus {
        let shared = &self.shared;
        TrackStatus {
            state: TrackState::from_u8(shared.state.load(Ordering::Relaxed)),
            playhead_frames: shared.playhead.load(Ordering::Relaxed),
            length_frames: shared.length.load(Ordering::Relaxed),
            input_peak: f32::from_bits(shared.input_peak.swap(0, Ordering::Relaxed)),
            output_peak: f32::from_bits(shared.output_peak.swap(0, Ordering::Relaxed)),
        }
    }
}

/// Creates the command queue and status cell shared by the engine and its [`Remote`].
pub(crate) fn channel() -> (Consumer<Command>, Arc<Shared>, Remote) {
    let (producer, consumer) = RingBuffer::new(QUEUE_CAPACITY);
    let shared = Arc::new(Shared::default());
    let remote = Remote {
        commands: producer,
        shared: Arc::clone(&shared),
    };
    (consumer, shared, remote)
}
