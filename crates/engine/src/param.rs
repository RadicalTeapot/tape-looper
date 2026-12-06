//! The per-track parameter table: every per-track control is a parameter with an id, a range, a unit
//! and a slew, so the UI, session files and later MIDI, OSC and CV all drive the same values.
//!
//! POC 1 has two parameters; POC 2 adds speed, reverse, loop points, crossfade, volume and pan.

/// A per-track parameter. Set one with [`Command::SetParam`](crate::Command::SetParam).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParamId {
    /// What Record does on a track that already has tape: 1 (on) mixes the input into the tape,
    /// 0 (off) replaces the tape in place. Switching it mid-recording fades between the two.
    Overdub,
    /// How much of the old tape survives an overdub pass, 0.0 to 1.0. At 1.0 layers stack forever;
    /// below it, older layers fade a little on every pass. Replace mode ignores it.
    Feedback,
}

impl ParamId {
    /// Every parameter, in table order.
    pub const ALL: [ParamId; 2] = [ParamId::Overdub, ParamId::Feedback];

    /// Number of parameters in the table.
    pub(crate) const COUNT: usize = Self::ALL.len();

    /// The parameter's range, default, unit and slew.
    pub fn spec(self) -> &'static ParamSpec {
        &SPECS[self as usize]
    }
}

/// How a parameter's value is shown and set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// Off (0.0) or on (1.0). Values in between are rounded.
    Toggle,
    /// A fraction from 0.0 to 1.0, shown as a percentage.
    Percent,
}

/// One row of the parameter table.
#[derive(Debug)]
pub struct ParamSpec {
    /// Which parameter this row describes.
    pub id: ParamId,
    /// Display name.
    pub name: &'static str,
    /// Smallest value.
    pub min: f32,
    /// Largest value.
    pub max: f32,
    /// Value of a new track.
    pub default: f32,
    /// How the value is shown and set.
    pub unit: Unit,
    /// Time for the DSP to move across the whole range, in milliseconds. Changes never reach the
    /// audio as a step.
    pub slew_ms: f32,
}

impl ParamSpec {
    /// Clamps `value` into range (and rounds a toggle).
    pub fn clamp(&self, value: f32) -> f32 {
        let value = if value.is_nan() { self.default } else { value };
        let value = value.clamp(self.min, self.max);
        match self.unit {
            Unit::Toggle => value.round(),
            Unit::Percent => value,
        }
    }
}

static SPECS: [ParamSpec; ParamId::COUNT] = [
    ParamSpec {
        id: ParamId::Overdub,
        name: "Overdub",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: Unit::Toggle,
        slew_ms: 20.0,
    },
    ParamSpec {
        id: ParamId::Feedback,
        name: "Feedback",
        min: 0.0,
        max: 1.0,
        default: 1.0,
        unit: Unit::Percent,
        slew_ms: 20.0,
    },
];

/// A value that moves toward its target at a fixed rate, one step per frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Smoothed {
    value: f32,
    target: f32,
    step: f32,
}

impl Smoothed {
    /// Starts at `value`, moving `step` per frame toward later targets.
    pub(crate) fn new(value: f32, step: f32) -> Self {
        Self {
            value,
            target: value,
            step,
        }
    }

    /// For a parameter: starts at its default and crosses its whole range in its slew time.
    pub(crate) fn for_param(spec: &ParamSpec, sample_rate: f32) -> Self {
        let frames = (spec.slew_ms * 1e-3 * sample_rate).max(1.0);
        Self::new(spec.default, (spec.max - spec.min) / frames)
    }

    pub(crate) fn set(&mut self, target: f32) {
        self.target = target;
    }

    /// Sets value and target at once, with no slew. Only for silent moments.
    pub(crate) fn reset(&mut self, value: f32) {
        self.value = value;
        self.target = value;
    }

    /// Advances one frame and returns the new value.
    pub(crate) fn next(&mut self) -> f32 {
        if self.value < self.target {
            self.value = (self.value + self.step).min(self.target);
        } else if self.value > self.target {
            self.value = (self.value - self.step).max(self.target);
        }
        self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_matches_its_id_and_its_default_is_in_range() {
        for id in ParamId::ALL {
            let spec = id.spec();
            assert_eq!(spec.id, id);
            assert!(spec.min <= spec.default && spec.default <= spec.max);
            assert!(spec.slew_ms > 0.0);
        }
    }

    #[test]
    fn values_are_clamped_and_toggles_rounded() {
        assert_eq!(ParamId::Feedback.spec().clamp(1.7), 1.0);
        assert_eq!(ParamId::Feedback.spec().clamp(-1.0), 0.0);
        assert_eq!(ParamId::Feedback.spec().clamp(f32::NAN), 1.0);
        assert_eq!(ParamId::Overdub.spec().clamp(0.4), 0.0);
        assert_eq!(ParamId::Overdub.spec().clamp(0.6), 1.0);
    }

    #[test]
    fn smoothed_values_reach_their_target_in_the_slew_time_without_overshoot() {
        let mut value = Smoothed::for_param(ParamId::Feedback.spec(), 48_000.0);
        value.set(0.0);
        let frames = (0..2000).take_while(|_| value.next() > 0.0).count() + 1;
        // 20 ms at 48 kHz, give or take a frame of float rounding.
        assert!((959..=961).contains(&frames), "{frames} frames");
        assert_eq!(value.next(), 0.0);
    }
}
