//! The latency offset the engine uses to place overdubs: what the backend measures, plus the trim from
//! the config file.
//!
//! The backend's measurement settles about a second after audio starts and can move a little while it
//! runs. The offset follows it, but never while the track is recording onto existing tape: moving the
//! write head mid-pass would leave a seam in the overdub. A new value waits for the punch-out.

use backend::Latency;
use engine::TrackState;

/// Offset in frames for a measured latency and a trim in milliseconds:
/// `round_trip + trim × rate`, rounded, never below zero. A trim that is not a number counts as zero.
pub fn offset_frames(latency: Latency, trim_ms: f32, sample_rate: u32) -> u32 {
    let trim_ms = if trim_ms.is_finite() { trim_ms } else { 0.0 };
    let frames =
        f64::from(latency.round_trip_frames()) + f64::from(trim_ms) * 1e-3 * f64::from(sample_rate);
    frames.round().clamp(0.0, f64::from(u32::MAX)) as u32
}

/// Decides when the engine needs a new latency offset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatencyOffset {
    sent: Option<u32>,
}

impl LatencyOffset {
    /// Nothing sent yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The offset to send now, if any: when the wanted offset differs from the one the engine has and
    /// the track is not recording onto tape. Call [`sent`](Self::sent) once the command is queued.
    pub fn due(
        &self,
        latency: Latency,
        trim_ms: f32,
        sample_rate: u32,
        state: TrackState,
    ) -> Option<u32> {
        let wanted = offset_frames(latency, trim_ms, sample_rate);
        (state != TrackState::Recording && self.sent != Some(wanted)).then_some(wanted)
    }

    /// Records that `frames` was queued for the engine.
    pub fn sent(&mut self, frames: u32) {
        self.sent = Some(frames);
    }

    /// The offset the engine was last sent, in frames.
    pub fn current(&self) -> Option<u32> {
        self.sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATENCY: Latency = Latency {
        input_frames: 300,
        output_frames: 660,
    };

    #[test]
    fn the_offset_is_the_round_trip_plus_the_trim() {
        assert_eq!(offset_frames(LATENCY, 0.0, 48_000), 960);
        assert_eq!(offset_frames(LATENCY, 2.0, 48_000), 1056);
        assert_eq!(offset_frames(LATENCY, -1.5, 48_000), 888);
        // 0.01 ms at 48 kHz is 0.48 frames: rounded, not truncated.
        assert_eq!(offset_frames(LATENCY, 0.011, 48_000), 961);
    }

    #[test]
    fn the_offset_never_goes_below_zero_and_ignores_a_broken_trim() {
        assert_eq!(offset_frames(LATENCY, -100.0, 48_000), 0);
        assert_eq!(offset_frames(LATENCY, f32::NAN, 48_000), 960);
        assert_eq!(offset_frames(LATENCY, f32::INFINITY, 48_000), 960);
    }

    #[test]
    fn a_new_offset_is_sent_once_and_again_only_when_it_changes() {
        let mut offset = LatencyOffset::new();
        let due = offset.due(LATENCY, 0.0, 48_000, TrackState::Empty);
        assert_eq!(due, Some(960));
        offset.sent(960);
        assert_eq!(offset.due(LATENCY, 0.0, 48_000, TrackState::Playing), None);
        assert_eq!(
            offset.due(LATENCY, 1.0, 48_000, TrackState::Playing),
            Some(1008)
        );
        assert_eq!(offset.current(), Some(960));
    }

    #[test]
    fn the_offset_holds_still_while_recording_onto_tape() {
        let mut offset = LatencyOffset::new();
        offset.sent(960);
        let moved = Latency {
            input_frames: 400,
            ..LATENCY
        };
        assert_eq!(offset.due(moved, 0.0, 48_000, TrackState::Recording), None);
        // The first take is not latency-compensated, so the offset may move during it.
        assert_eq!(
            offset.due(moved, 0.0, 48_000, TrackState::FirstTake),
            Some(1060)
        );
        assert_eq!(
            offset.due(moved, 0.0, 48_000, TrackState::Playing),
            Some(1060)
        );
    }
}
