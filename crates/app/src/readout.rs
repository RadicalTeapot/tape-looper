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

/// One line per kind of fault that happened between two health readings, with the details of the
/// latest one, such as `"ring ran dry: 112 frames short, last input packet 21.3 ms before"`. Empty if
/// nothing happened. A count above one is shown as `"×3"`; the details are then the latest one's.
pub fn faults(before: &Health, after: &Health) -> Vec<String> {
    let (old, new) = (&before.faults, &after.faults);
    let ms = |us: u32| f64::from(us) / 1e3;
    let times = |n: u64| {
        if n > 1 {
            format!(" ×{n}")
        } else {
            String::new()
        }
    };
    let mut lines = Vec::new();
    let mut add = |count: u64, text: String| {
        if count > 0 {
            lines.push(text.replacen("{times}", &times(count), 1));
        }
    };

    let output_xruns = new.output_xruns.saturating_sub(old.output_xruns);
    let input_xruns = new.input_xruns.saturating_sub(old.input_xruns);
    let other_xruns = after
        .xruns
        .saturating_sub(before.xruns)
        .saturating_sub(output_xruns + input_xruns);
    add(
        output_xruns,
        format!(
            "output dropout{{times}}: block played {:.1} ms after the previous one ended, callback {:.1} ms late",
            ms(new.last_xrun_gap_us),
            ms(new.last_xrun_lateness_us)
        ),
    );
    add(input_xruns, "input driver flagged a gap{times}".to_owned());
    add(other_xruns, "output driver flagged a gap{times}".to_owned());
    add(
        after.ring_underruns.saturating_sub(before.ring_underruns),
        format!(
            "ring ran dry{{times}}: {} frames short, last input packet {:.1} ms before",
            new.last_underrun_short_frames,
            ms(new.last_underrun_input_age_us)
        ),
    );
    add(
        after.ring_overflows.saturating_sub(before.ring_overflows),
        "ring overflowed{times}".to_owned(),
    );
    add(
        new.late_inputs.saturating_sub(old.late_inputs),
        format!(
            "late input packet{{times}}: {:.1} ms late",
            ms(new.last_late_input_us)
        ),
    );
    add(
        new.late_outputs.saturating_sub(old.late_outputs),
        format!(
            "late output callback{{times}}: {:.1} ms late",
            ms(new.last_late_output_us)
        ),
    );
    add(
        new.slow_callbacks.saturating_sub(old.slow_callbacks),
        format!(
            "slow process call{{times}}: {:.2} ms of a {:.2} ms budget",
            ms(new.last_slow_callback_us),
            ms(after.budget_us)
        ),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::Faults;

    fn quiet() -> Health {
        Health {
            state: StreamState::Running,
            callbacks: 100,
            xruns: 1,
            ring_underruns: 0,
            ring_overflows: 0,
            ring_fill_frames: 400,
            drift_ppm: 0.0,
            worst_callback_us: 450,
            budget_us: 10_000,
            faults: Faults {
                input_xruns: 1,
                ..Faults::default()
            },
        }
    }

    #[test]
    fn no_change_means_no_fault_lines() {
        assert!(faults(&quiet(), &quiet()).is_empty());
    }

    #[test]
    fn each_kind_of_fault_gets_a_line_with_its_latest_details() {
        let before = quiet();
        let after = Health {
            xruns: before.xruns + 4,
            ring_underruns: 1,
            ring_overflows: 2,
            faults: Faults {
                input_xruns: 2,
                output_xruns: 2,
                last_xrun_gap_us: 9_800,
                last_xrun_lateness_us: 16_400,
                late_outputs: 1,
                last_late_output_us: 16_400,
                late_inputs: 1,
                last_late_input_us: 11_400,
                last_underrun_short_frames: 112,
                last_underrun_input_age_us: 21_300,
                slow_callbacks: 1,
                last_slow_callback_us: 16_390,
            },
            ..before
        };
        assert_eq!(
            faults(&before, &after),
            [
                "output dropout ×2: block played 9.8 ms after the previous one ended, callback 16.4 ms late",
                "input driver flagged a gap",
                "output driver flagged a gap",
                "ring ran dry: 112 frames short, last input packet 21.3 ms before",
                "ring overflowed ×2",
                "late input packet: 11.4 ms late",
                "late output callback: 16.4 ms late",
                "slow process call: 16.39 ms of a 10.00 ms budget",
            ]
        );
    }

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
