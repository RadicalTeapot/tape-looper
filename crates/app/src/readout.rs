//! Plain-text lines describing the stream and the track, shared by the window's readout and the
//! subcommands' progress output.

use backend::{Direction, Health, Latency, StreamState};
use engine::{TrackState, TrackStatus};

/// Frames as seconds with two decimals, such as `"4.27 s"`.
pub fn seconds(frames: usize, sample_rate: u32) -> String {
    format!("{:.2} s", frames as f64 / f64::from(sample_rate.max(1)))
}

/// Frames as milliseconds with one decimal, such as `"20.0 ms"`.
pub fn millis(frames: f64, sample_rate: u32) -> String {
    format!("{:.1} ms", frames * 1e3 / f64::from(sample_rate.max(1)))
}

/// A peak level in dBFS, such as `"-12.0 dBFS"`, or `"-inf dBFS"` for silence.
pub fn dbfs(peak: f32) -> String {
    if peak > 0.0 {
        format!("{:.1} dBFS", 20.0 * peak.log10())
    } else {
        "-inf dBFS".to_owned()
    }
}

/// The track's state as a word or two. `overdub` says what Record on tape does (overdub or replace).
pub fn state(state: TrackState, overdub: bool) -> &'static str {
    match (state, overdub) {
        (TrackState::Empty, _) => "Empty",
        (TrackState::FirstTake, _) => "Recording first take",
        (TrackState::Playing, _) => "Playing",
        (TrackState::Recording, true) => "Overdubbing",
        (TrackState::Recording, false) => "Replacing",
        (TrackState::Stopped, _) => "Stopped",
    }
}

/// `"1.23 s / 4.00 s"`: where the playhead is in the loop.
pub fn position(status: &TrackStatus, sample_rate: u32) -> String {
    format!(
        "{} / {}",
        seconds(status.playhead_frames, sample_rate),
        seconds(status.length_frames, sample_rate)
    )
}

/// The latency sum: measured input and output, the trim, and the offset the engine uses.
pub fn latency(latency: Latency, trim_ms: f32, offset: Option<u32>, sample_rate: u32) -> String {
    let ms = |frames: u32| millis(f64::from(frames), sample_rate);
    let offset = offset.map_or_else(
        || "not sent yet".to_owned(),
        |frames| format!("{} ({frames} frames)", ms(frames)),
    );
    format!(
        "in {} + out {} + trim {trim_ms:.1} ms = offset {offset}",
        ms(latency.input_frames),
        ms(latency.output_frames)
    )
}

/// The health counters on one line.
pub fn health(health: &Health) -> String {
    let state = match health.state {
        StreamState::Running => "running",
        StreamState::DeviceLost(Direction::Input) => "INPUT DEVICE LOST",
        StreamState::DeviceLost(Direction::Output) => "OUTPUT DEVICE LOST",
    };
    format!(
        "{state} · xruns {} · ring under/over {}/{} · fill {} · drift {:+.0} ppm · \
         worst callback {:.2} / {:.2} ms",
        health.xruns,
        health.ring_underruns,
        health.ring_overflows,
        health.ring_fill_frames,
        health.drift_ppm,
        f64::from(health.worst_callback_us) / 1e3,
        f64::from(health.budget_us) / 1e3,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_times_read_naturally() {
        assert_eq!(dbfs(1.0), "0.0 dBFS");
        assert_eq!(dbfs(0.25), "-12.0 dBFS");
        assert_eq!(dbfs(0.0), "-inf dBFS");
        assert_eq!(seconds(96_000, 48_000), "2.00 s");
        assert_eq!(millis(480.0, 48_000), "10.0 ms");
    }

    #[test]
    fn the_latency_line_shows_the_sum() {
        let line = latency(
            Latency {
                input_frames: 480,
                output_frames: 960,
            },
            1.5,
            Some(1512),
            48_000,
        );
        assert_eq!(
            line,
            "in 10.0 ms + out 20.0 ms + trim 1.5 ms = offset 31.5 ms (1512 frames)"
        );
    }
}
