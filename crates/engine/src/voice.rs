//! Voices: the only thing that moves a playhead.
//!
//! A track reads its tape through a pair of voices. Every jump of the playhead (loop wrap, retrigger,
//! start from silence) starts the idle voice at the new position and crossfades the two with an
//! equal-power curve; a stop fades the voices out. The same pair type also drives the write head,
//! which replays the read head's moves late by the latency offset (see [`crate::track`]).

use std::f32::consts::FRAC_PI_2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fade {
    #[default]
    Still,
    In,
    Out,
}

/// One playhead with its own fade.
#[derive(Clone, Copy, Debug, Default)]
struct Voice {
    /// Tape frame this voice reads (or writes) on the current frame.
    pos: usize,
    /// Fade progress in frames, 0 (silent) to the fade length (full gain).
    ramp: u32,
    fade: Fade,
}

impl Voice {
    fn audible(&self) -> bool {
        self.ramp > 0 || self.fade == Fade::In
    }
}

/// Two voices and the crossfade between them.
#[derive(Clone, Debug)]
pub(crate) struct VoicePair {
    voices: [Voice; 2],
    /// The voice that is playing or fading in; `None` when stopped.
    active: Option<usize>,
    /// Crossfade length in frames.
    fade_frames: u32,
}

impl VoicePair {
    pub(crate) fn new(fade_frames: usize) -> Self {
        Self {
            voices: [Voice::default(); 2],
            active: None,
            fade_frames: u32::try_from(fade_frames.max(1)).unwrap_or(u32::MAX),
        }
    }

    /// True while either voice is fading in or out.
    pub(crate) fn fading(&self) -> bool {
        self.voices.iter().any(|v| v.fade != Fade::Still)
    }

    /// Position of the voice that is playing or fading in.
    pub(crate) fn active_pos(&self) -> Option<usize> {
        self.active.map(|a| self.voices[a].pos)
    }

    /// Starts the idle voice at `to`, fading it in while the active voice (if any) fades out and
    /// reads on from where it is. If a crossfade is already under way, the quieter voice is cut to
    /// make room, which can click: the read head waits for [`fading`](Self::fading) to clear first.
    pub(crate) fn jump(&mut self, to: usize) {
        let idle = match self.active {
            Some(active) => 1 - active,
            None => usize::from(self.voices[1].ramp < self.voices[0].ramp),
        };
        if let Some(active) = self.active {
            self.voices[active].fade = Fade::Out;
        }
        self.voices[idle] = Voice {
            pos: to,
            ramp: 0,
            fade: Fade::In,
        };
        self.active = Some(idle);
    }

    /// Fades out every audible voice.
    pub(crate) fn stop(&mut self) {
        for voice in &mut self.voices {
            if voice.audible() {
                voice.fade = Fade::Out;
            }
        }
        self.active = None;
    }

    /// Silences both voices at once, with no fade. Only for a head that writes nothing audible.
    pub(crate) fn halt(&mut self) {
        self.voices = [Voice::default(); 2];
        self.active = None;
    }

    /// Calls `f(position, gain)` for each audible voice on the current frame.
    pub(crate) fn for_each_audible(&self, mut f: impl FnMut(usize, f32)) {
        for voice in &self.voices {
            if voice.audible() {
                let progress = voice.ramp as f32 / self.fade_frames as f32;
                f(voice.pos, (progress * FRAC_PI_2).sin());
            }
        }
    }

    /// Moves every audible voice one frame along the tape (1x) and one frame through its fade.
    pub(crate) fn advance(&mut self) {
        for voice in &mut self.voices {
            if voice.audible() {
                voice.pos += 1;
            }
            match voice.fade {
                Fade::In => {
                    voice.ramp += 1;
                    if voice.ramp >= self.fade_frames {
                        voice.ramp = self.fade_frames;
                        voice.fade = Fade::Still;
                    }
                }
                Fade::Out => {
                    voice.ramp = voice.ramp.saturating_sub(1);
                    if voice.ramp == 0 {
                        voice.fade = Fade::Still;
                    }
                }
                Fade::Still => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gains(pair: &VoicePair) -> Vec<(usize, f32)> {
        let mut out = Vec::new();
        pair.for_each_audible(|pos, gain| out.push((pos, gain)));
        out
    }

    #[test]
    fn a_jump_crossfades_with_equal_power_and_the_old_voice_reads_on() {
        let mut pair = VoicePair::new(4);
        pair.jump(0);
        for _ in 0..10 {
            pair.advance();
        }
        assert_eq!(gains(&pair), vec![(10, 1.0)]);
        pair.jump(100);
        for k in 0..4 {
            let g = gains(&pair);
            assert_eq!(g.len(), 2);
            let power: f32 = g.iter().map(|(_, gain)| gain * gain).sum();
            assert!((power - 1.0).abs() < 1e-6, "equal power at step {k}");
            let positions: Vec<usize> = g.iter().map(|(pos, _)| *pos).collect();
            assert!(positions.contains(&(10 + k)) && positions.contains(&(100 + k)));
            assert!(pair.fading());
            pair.advance();
        }
        assert!(!pair.fading());
        assert_eq!(gains(&pair), vec![(104, 1.0)]);
        assert_eq!(pair.active_pos(), Some(104));
    }

    #[test]
    fn a_stop_fades_out_and_then_the_pair_is_silent() {
        let mut pair = VoicePair::new(4);
        pair.jump(0);
        for _ in 0..4 {
            pair.advance();
        }
        pair.stop();
        assert_eq!(pair.active_pos(), None);
        let mut last = 1.0;
        for _ in 0..4 {
            let g = gains(&pair)[0].1;
            assert!(g <= last);
            last = g;
            pair.advance();
        }
        assert!(gains(&pair).is_empty());
        assert!(!pair.fading());
    }
}
