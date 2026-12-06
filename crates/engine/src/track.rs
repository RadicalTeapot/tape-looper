//! One track: a stereo tape, its transport, a read head and a write head.
//!
//! - **First take.** Record on an empty track writes the input straight onto the tape from frame 0.
//!   Record, Play or Stop closes it: the length is what was played, and the loop starts at once (or
//!   stays stopped after Stop). The tape keeps recording one crossfade time of tail past the end, so
//!   the outgoing voice at a wrap has real material to read. A take shorter than two crossfade times
//!   keeps recording until it reaches that minimum; at the tape limit it closes on its own.
//! - **Read head.** A [`VoicePair`]. When the playing voice reaches the end point, the idle voice
//!   starts at the start point and the two crossfade while the old one reads into the tail. Play from
//!   silence fades in; Stop and Clear fade out.
//! - **Write head.** Overdubs land where the player heard the tape, one latency offset behind the read
//!   head. The write head is a second voice pair that replays every move of the read head (each jump
//!   and stop is logged with its frame time) exactly `offset` frames later, so writes cross the loop
//!   seam the same way the reads did, weighted by the same fade gains.
//! - **Punch in and out** ramp the record level over the crossfade time. The new tape is
//!   `old * (1 - g * (1 - keep)) + input * g`, where `g` is the record level times the write voice's
//!   gain and `keep` is the feedback when Overdub is on and 0 when it is off.

use crate::command::{Command, TrackState};
use crate::param::{ParamId, Smoothed};
use crate::voice::VoicePair;

/// Tape channels. POC 1 tapes are always stereo; a mono input is recorded to both.
pub(crate) const CHANNELS: usize = 2;

/// What happens once the first take closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterTake {
    Play,
    Stop,
}

/// A move of the read head, replayed later by the write head.
#[derive(Clone, Copy, Debug)]
enum HeadMove {
    Jump(usize),
    Stop,
}

/// The read head's recent moves, with the frame each happened on. Fixed size: if moves pile up faster
/// than the write head consumes them (a huge offset over a tiny loop), the oldest are dropped.
#[derive(Debug)]
struct MoveLog {
    moves: [(u64, HeadMove); MoveLog::CAPACITY],
    start: usize,
    len: usize,
}

impl MoveLog {
    const CAPACITY: usize = 64;

    fn new() -> Self {
        Self {
            moves: [(0, HeadMove::Stop); Self::CAPACITY],
            start: 0,
            len: 0,
        }
    }

    fn push(&mut self, at: u64, head_move: HeadMove) {
        if self.len == Self::CAPACITY {
            self.start = (self.start + 1) % Self::CAPACITY;
            self.len -= 1;
        }
        self.moves[(self.start + self.len) % Self::CAPACITY] = (at, head_move);
        self.len += 1;
    }

    /// Removes and returns the oldest move if it happened at or before `time`.
    fn pop_due(&mut self, time: u64) -> Option<HeadMove> {
        let (at, head_move) = self.moves[self.start];
        if self.len == 0 || at > time {
            return None;
        }
        self.start = (self.start + 1) % Self::CAPACITY;
        self.len -= 1;
        Some(head_move)
    }

    fn clear(&mut self) {
        self.len = 0;
    }
}

/// See the [module docs](self).
pub(crate) struct Track {
    tape: [Vec<f32>; CHANNELS],
    /// Longest loop, in frames; the tape holds one crossfade more for the tail.
    max_length: usize,
    /// Crossfade (and punch ramp, and tail) length in frames.
    fade: usize,
    state: TrackState,
    /// Loop length in frames; 0 when empty or during the first take.
    length: usize,
    /// Frames written so far by the first take.
    take_frames: usize,
    close_after: Option<AfterTake>,
    /// Tail frames still to record after the first take closed.
    tail_left: usize,
    read: VoicePair,
    write: VoicePair,
    moves: MoveLog,
    /// A retrigger waiting for a crossfade in progress to finish.
    restart_pending: bool,
    record: Smoothed,
    params: [Smoothed; ParamId::COUNT],
    /// Write head delay behind the read head, in frames.
    offset: u64,
    /// Frames processed so far.
    now: u64,
}

impl Track {
    /// Allocates the tape; call off the audio thread.
    pub(crate) fn new(sample_rate: f32, max_length: usize, fade: usize) -> Self {
        let fade = fade.max(1);
        let max_length = max_length.max(2 * fade);
        Self {
            tape: std::array::from_fn(|_| vec![0.0; max_length + fade]),
            max_length,
            fade,
            state: TrackState::Empty,
            length: 0,
            take_frames: 0,
            close_after: None,
            tail_left: 0,
            read: VoicePair::new(fade),
            write: VoicePair::new(fade),
            moves: MoveLog::new(),
            restart_pending: false,
            record: Smoothed::new(0.0, 1.0 / fade as f32),
            params: ParamId::ALL.map(|id| Smoothed::for_param(id.spec(), sample_rate)),
            offset: 0,
            now: 0,
        }
    }

    pub(crate) fn state(&self) -> TrackState {
        self.state
    }

    /// Loop length in frames; during the first take, the frames recorded so far.
    pub(crate) fn length(&self) -> usize {
        match self.state {
            TrackState::FirstTake => self.take_frames,
            _ => self.length,
        }
    }

    /// Where the track is: the record position during the first take, else the playing voice's
    /// position (0 when stopped).
    pub(crate) fn playhead(&self) -> usize {
        match self.state {
            TrackState::FirstTake => self.take_frames,
            _ => self.read.active_pos().unwrap_or(0).min(self.length),
        }
    }

    /// Applies one command. Takes effect on the next frame.
    pub(crate) fn command(&mut self, command: Command) {
        use TrackState::*;
        match command {
            Command::Record => match self.state {
                Empty => self.start_first_take(),
                FirstTake => self.close_after = Some(AfterTake::Play),
                Playing => self.punch(true),
                Recording => self.punch(false),
                Stopped => {
                    self.restart();
                    self.punch(true);
                }
            },
            Command::Play => match self.state {
                Empty => {}
                FirstTake => self.close_after = Some(AfterTake::Play),
                Playing => self.restart(),
                Recording => self.punch(false),
                Stopped => {
                    self.restart();
                    self.state = Playing;
                }
            },
            Command::Stop => match self.state {
                Empty | Stopped => {}
                FirstTake => self.close_after = Some(AfterTake::Stop),
                Playing | Recording => {
                    self.record.set(0.0);
                    self.restart_pending = false;
                    self.read.stop();
                    self.moves.push(self.now, HeadMove::Stop);
                    self.state = Stopped;
                }
            },
            Command::Clear => {
                self.read.stop();
                self.write.halt();
                self.moves.clear();
                self.record.reset(0.0);
                self.restart_pending = false;
                self.close_after = None;
                self.tail_left = 0;
                self.length = 0;
                self.take_frames = 0;
                self.state = Empty;
            }
            Command::SetParam(id, value) => self.params[id as usize].set(id.spec().clamp(value)),
            Command::SetLatencyOffset { frames } => self.offset = u64::from(frames),
        }
    }

    fn start_first_take(&mut self) {
        self.state = TrackState::FirstTake;
        self.take_frames = 0;
        self.close_after = None;
        self.tail_left = 0;
    }

    /// Punches in (`true`) or out on a track that is playing.
    fn punch(&mut self, on: bool) {
        self.record.set(if on { 1.0 } else { 0.0 });
        self.state = if on {
            TrackState::Recording
        } else {
            TrackState::Playing
        };
    }

    /// Plays from the start point, crossfading from wherever the read head is. Waits for a crossfade
    /// in progress to finish first, so no voice is ever cut.
    fn restart(&mut self) {
        if self.read.fading() {
            self.restart_pending = true;
        } else {
            self.jump_read(0);
        }
    }

    fn jump_read(&mut self, to: usize) {
        self.restart_pending = false;
        self.read.jump(to);
        self.moves.push(self.now, HeadMove::Jump(to));
    }

    fn close_first_take(&mut self, after: AfterTake) {
        self.length = self.take_frames;
        self.tail_left = self.fade;
        self.close_after = None;
        match after {
            AfterTake::Play => {
                self.state = TrackState::Playing;
                self.jump_read(0);
            }
            AfterTake::Stop => self.state = TrackState::Stopped,
        }
    }

    /// Processes one frame: reads the tape, records, and returns the track's output.
    pub(crate) fn frame(&mut self, input: [f32; CHANNELS]) -> [f32; CHANNELS] {
        // Transport moves happen first, so a voice started on this frame also reads on it.
        if self.state == TrackState::FirstTake {
            let due = self.take_frames >= self.max_length
                || (self.close_after.is_some() && self.take_frames >= 2 * self.fade);
            if due {
                self.close_first_take(self.close_after.unwrap_or(AfterTake::Play));
            }
        }
        if self.restart_pending && !self.read.fading() {
            self.jump_read(0);
        }
        if self.length > 0
            && !self.read.fading()
            && self.read.active_pos().is_some_and(|pos| pos >= self.length)
        {
            self.jump_read(0);
        }

        let mut output = [0.0; CHANNELS];
        let tape = &self.tape;
        self.read.for_each_audible(|pos, gain| {
            for (out, channel) in output.iter_mut().zip(tape) {
                *out += gain * channel.get(pos).copied().unwrap_or(0.0);
            }
        });

        if self.state == TrackState::FirstTake {
            for (channel, sample) in self.tape.iter_mut().zip(input) {
                channel[self.take_frames] = sample;
            }
            self.take_frames += 1;
        }
        if self.tail_left > 0 {
            let pos = self.length + self.fade - self.tail_left;
            for (channel, sample) in self.tape.iter_mut().zip(input) {
                channel[pos] = sample;
            }
            self.tail_left -= 1;
        }

        // The write head replays the read head's moves `offset` frames late.
        if let Some(due) = self.now.checked_sub(self.offset) {
            while let Some(head_move) = self.moves.pop_due(due) {
                match head_move {
                    HeadMove::Jump(to) => self.write.jump(to),
                    HeadMove::Stop => self.write.stop(),
                }
            }
        }
        let level = self.record.next();
        let overdub = self.params[ParamId::Overdub as usize].next();
        let feedback = self.params[ParamId::Feedback as usize].next();
        if level > 0.0 {
            let keep = overdub * feedback;
            let tape = &mut self.tape;
            self.write.for_each_audible(|pos, gain| {
                let g = level * gain;
                let old_gain = 1.0 - g * (1.0 - keep);
                for (channel, sample) in tape.iter_mut().zip(input) {
                    if let Some(old) = channel.get_mut(pos) {
                        *old = *old * old_gain + sample * g;
                    }
                }
            });
        }

        self.read.advance();
        self.write.advance();
        self.now += 1;
        output
    }

    /// The tape's samples, for tests.
    #[cfg(test)]
    pub(crate) fn tape(&self, channel: usize) -> &[f32] {
        &self.tape[channel]
    }
}
