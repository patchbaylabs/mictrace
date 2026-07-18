//! Big LTC Window + transport-strip mini LTC (spec/05-desktop-ui.md §5.5,
//! TODO M3.14): pure view-model (digit/fps/lock/freewheel formatting) plus
//! the seven-segment glyph table, both egui-independent so they're testable
//! without a UI context — `viewmodel.rs`'s established convention for this
//! crate. `app.rs` is the only place that touches `egui::Painter`: it scales
//! [`SEGMENT_ENDPOINTS`] into each digit's on-screen rect and colors them
//! from [`LtcReadoutVm::state`].
//!
//! Scope cut (spec is normative — matching this branch's own precedent for
//! "the detector/decoder module exists but nothing feeds it a live reading
//! yet", set by M3.13's SCP lane and M3.9-M3.12's `scp_score` field):
//! `mictrace_engine::ltc::LtcDecoder` (M3.8) is a standalone module, not
//! wired into `tick.rs`'s per-channel pipeline, and `ltc_source: bool`
//! (spec/04 §4.1, "this channel carries LTC") lives on the full `Channel`
//! entity that `mictrace_core::project::ChannelEntry`'s own doc comment
//! defers to "M3-M5" — there is nowhere in this codebase yet to designate
//! *which* channel is the LTC source, let alone a live decoder tapping it.
//! Wiring that is real-time engine/core work, out of scope for a task whose
//! own TODO line reads "UI: Big LTC window ... + transport-strip mini LTC"
//! (no engine/core work listed). [`build_ltc_readout`] therefore takes an
//! `Option<LtcFrame>` — `app.rs` always passes `None` today, which renders
//! the spec-required "no signal" state (dashes, dim digits) rather than a
//! fabricated timecode — and the window paints correctly the moment a later
//! integration task starts feeding it real decoder output.
//!
//! Second scope cut, same reasoning: spec/05 §5.5's "Also rendered mini ...
//! on the LTC source channel's card" is out — there's no `ltc_source`
//! designation anywhere in the data model to hang a per-card badge off yet
//! (mirrors M3.13's identical cut of the Timeline header's mic-asset chip
//! for want of `MicAsset`). TODO's own M3.14 line only lists the big window
//! plus the transport-strip mini, matching this cut.

use mictrace_engine::ltc::{Fps, LtcFrame};

/// What the big window + transport-strip mini readouts paint — pure data,
/// no egui, so it's testable without a UI context (mirrors every other
/// `*Vm` in this crate, e.g. `viewmodel::TransportStripVm`).
#[derive(Debug, Clone, PartialEq)]
pub struct LtcReadoutVm {
    /// `"--:--:--:--"` in [`LtcReadoutState::NoSignal`], else `HH:MM:SS:FF`
    /// zero-padded.
    pub digits: String,
    /// `"--"` in [`LtcReadoutState::NoSignal`], else e.g. `"25"`/`"29.97"`.
    pub fps_label: String,
    pub drop_frame: bool,
    pub state: LtcReadoutState,
}

/// spec/05 §5.5: "lock indicator; freewheel shows dimmed digits + 'FREE'
/// and the age of last lock."
#[derive(Debug, Clone, PartialEq)]
pub enum LtcReadoutState {
    /// No decoder reading has ever arrived (no source configured, or none
    /// decoded since startup) — renders as dashes, never a fabricated
    /// `00:00:00:00`.
    NoSignal,
    /// Actively decoding, or within the decoder's own freewheel grace
    /// period (`mictrace_engine::ltc::FREEWHEEL_LOCK_LOSS_FRAMES` —
    /// `LtcFrame::locked` already absorbs that grace period, spec/02 §2.6)
    /// — solid, full-brightness digits.
    Locked,
    /// Freewheeling past the grace period: `LtcFrame::locked == false`.
    Freewheel { age_label: String },
}

fn fps_label(fps: Fps) -> &'static str {
    match fps {
        Fps::Fps24 => "24",
        Fps::Fps25 => "25",
        Fps::Fps2997Df => "29.97",
        Fps::Fps30 => "30",
    }
}

/// `age_frames` (whole video frames since the last fresh decode) as a
/// seconds readout, one decimal — same convention
/// `crate::viewmodel::behind_label` uses for the transport strip's own
/// "how long ago" readout, just expressed via the frame's own fps instead
/// of a sample rate.
fn age_label(age_frames: u32, fps: Fps) -> String {
    let secs = age_frames as f32 / fps.nominal();
    format!("{secs:.1}s")
}

/// Builds the big/mini readout from the decoder's latest reading (`None`
/// when nothing has ever decoded — see this module's doc comment for why
/// every caller in this codebase passes `None` today).
pub fn build_ltc_readout(frame: Option<LtcFrame>) -> LtcReadoutVm {
    let Some(frame) = frame else {
        return LtcReadoutVm {
            digits: "--:--:--:--".to_string(),
            fps_label: "--".to_string(),
            drop_frame: false,
            state: LtcReadoutState::NoSignal,
        };
    };
    let tc = frame.hms_f;
    let digits = format!(
        "{:02}:{:02}:{:02}:{:02}",
        tc.hours, tc.minutes, tc.seconds, tc.frames
    );
    let state = if frame.locked {
        LtcReadoutState::Locked
    } else {
        LtcReadoutState::Freewheel {
            age_label: age_label(frame.age_frames, frame.fps),
        }
    };
    LtcReadoutVm {
        digits,
        fps_label: fps_label(frame.fps).to_string(),
        drop_frame: frame.drop_frame,
        state,
    }
}

/// One seven-segment digit's lit pattern, indexed `a,b,c,d,e,f,g` (top,
/// top-right, bottom-right, bottom, bottom-left, top-left, middle) — the
/// standard calculator/digital-clock glyph table. `None` for any character
/// this display doesn't render — everything except `0`-`9` and `-` (the
/// placeholder digit [`build_ltc_readout`]'s `"--:--:--:--"` no-signal
/// state uses; only the middle segment lights).
pub fn digit_segments(c: char) -> Option<[bool; 7]> {
    match c {
        '0' => Some([true, true, true, true, true, true, false]),
        '1' => Some([false, true, true, false, false, false, false]),
        '2' => Some([true, true, false, true, true, false, true]),
        '3' => Some([true, true, true, true, false, false, true]),
        '4' => Some([false, true, true, false, false, true, true]),
        '5' => Some([true, false, true, true, false, true, true]),
        '6' => Some([true, false, true, true, true, true, true]),
        '7' => Some([true, true, true, false, false, false, false]),
        '8' => Some([true, true, true, true, true, true, true]),
        '9' => Some([true, true, true, true, false, true, true]),
        '-' => Some([false, false, false, false, false, false, true]),
        _ => None,
    }
}

/// Segment endpoints in a unit square (`0.0..=1.0`, y grows downward), one
/// `(x1, y1, x2, y2)` pair per segment in the same a..g order as
/// [`digit_segments`]. Plain tuples rather than an egui type — `app.rs`
/// scales/translates these into each digit's actual on-screen rect — so
/// this stays testable without a UI context.
pub const SEGMENT_ENDPOINTS: [(f32, f32, f32, f32); 7] = [
    (0.15, 0.02, 0.85, 0.02), // a: top
    (0.86, 0.04, 0.86, 0.48), // b: top-right
    (0.86, 0.52, 0.86, 0.96), // c: bottom-right
    (0.15, 0.98, 0.85, 0.98), // d: bottom
    (0.14, 0.52, 0.14, 0.96), // e: bottom-left
    (0.14, 0.04, 0.14, 0.48), // f: top-left
    (0.15, 0.50, 0.85, 0.50), // g: middle
];

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_engine::ltc::LtcTimecode;

    fn frame(
        hms_f: LtcTimecode,
        fps: Fps,
        drop_frame: bool,
        locked: bool,
        age_frames: u32,
    ) -> LtcFrame {
        LtcFrame {
            hms_f,
            fps,
            drop_frame,
            locked,
            user_bits: 0,
            age_frames,
        }
    }

    #[test]
    fn no_signal_reads_as_dashes_not_a_fabricated_timecode() {
        let vm = build_ltc_readout(None);
        assert_eq!(vm.digits, "--:--:--:--");
        assert_eq!(vm.fps_label, "--");
        assert!(!vm.drop_frame);
        assert_eq!(vm.state, LtcReadoutState::NoSignal);
    }

    #[test]
    fn locked_frame_formats_zero_padded_digits_and_fps() {
        let tc = LtcTimecode {
            hours: 1,
            minutes: 2,
            seconds: 3,
            frames: 4,
        };
        let vm = build_ltc_readout(Some(frame(tc, Fps::Fps25, false, true, 0)));
        assert_eq!(vm.digits, "01:02:03:04");
        assert_eq!(vm.fps_label, "25");
        assert!(!vm.drop_frame);
        assert_eq!(vm.state, LtcReadoutState::Locked);
    }

    #[test]
    fn freewheel_frame_reports_age_in_seconds_from_its_own_fps() {
        let tc = LtcTimecode::default();
        // 15 frames at 30 fps = 0.5 s.
        let vm = build_ltc_readout(Some(frame(tc, Fps::Fps30, false, false, 15)));
        match vm.state {
            LtcReadoutState::Freewheel { age_label } => assert_eq!(age_label, "0.5s"),
            other => panic!("expected Freewheel, got {other:?}"),
        }
    }

    #[test]
    fn drop_frame_flag_and_2997_label_carry_through() {
        let tc = LtcTimecode::default();
        let vm = build_ltc_readout(Some(frame(tc, Fps::Fps2997Df, true, true, 0)));
        assert_eq!(vm.fps_label, "29.97");
        assert!(vm.drop_frame);
    }

    #[test]
    fn every_fps_variant_has_a_distinct_label() {
        let tc = LtcTimecode::default();
        let labels: Vec<String> = [Fps::Fps24, Fps::Fps25, Fps::Fps2997Df, Fps::Fps30]
            .into_iter()
            .map(|fps| build_ltc_readout(Some(frame(tc, fps, false, true, 0))).fps_label)
            .collect();
        assert_eq!(labels, vec!["24", "25", "29.97", "30"]);
    }

    #[test]
    fn digit_segments_zero_is_all_but_the_middle_bar() {
        assert_eq!(
            digit_segments('0'),
            Some([true, true, true, true, true, true, false])
        );
    }

    #[test]
    fn digit_segments_one_is_just_the_right_side() {
        assert_eq!(
            digit_segments('1'),
            Some([false, true, true, false, false, false, false])
        );
    }

    #[test]
    fn digit_segments_eight_lights_every_segment() {
        assert_eq!(digit_segments('8'), Some([true; 7]));
    }

    #[test]
    fn digit_segments_dash_lights_only_the_middle_bar() {
        assert_eq!(
            digit_segments('-'),
            Some([false, false, false, false, false, false, true])
        );
    }

    #[test]
    fn digit_segments_rejects_non_digit_non_dash_characters() {
        assert_eq!(digit_segments(':'), None);
        assert_eq!(digit_segments('x'), None);
        assert_eq!(digit_segments(' '), None);
    }

    /// Pins every digit's lit-segment pattern against the standard
    /// seven-segment (calculator/digital-clock) encoding, `a..g` order —
    /// not just `is_some()`. A single flipped bool in [`digit_segments`]
    /// would silently corrupt the giant timecode display while every other
    /// test here stayed green, since '2'-'7' and '9' are otherwise
    /// unpinned.
    #[test]
    fn digit_segments_covers_zero_through_nine() {
        let expected: [(char, [bool; 7]); 10] = [
            ('0', [true, true, true, true, true, true, false]),
            ('1', [false, true, true, false, false, false, false]),
            ('2', [true, true, false, true, true, false, true]),
            ('3', [true, true, true, true, false, false, true]),
            ('4', [false, true, true, false, false, true, true]),
            ('5', [true, false, true, true, false, true, true]),
            ('6', [true, false, true, true, true, true, true]),
            ('7', [true, true, true, false, false, false, false]),
            ('8', [true, true, true, true, true, true, true]),
            ('9', [true, true, true, true, false, true, true]),
        ];
        for (c, pattern) in expected {
            assert_eq!(
                digit_segments(c),
                Some(pattern),
                "digit {c} segment pattern mismatch"
            );
        }
    }

    #[test]
    fn segment_endpoints_stay_within_the_unit_square() {
        assert_eq!(SEGMENT_ENDPOINTS.len(), 7);
        for &(x1, y1, x2, y2) in &SEGMENT_ENDPOINTS {
            for v in [x1, y1, x2, y2] {
                assert!((0.0..=1.0).contains(&v), "endpoint {v} out of unit square");
            }
        }
    }
}
