//! Diagnosis rule table v0 (spec/08-fault-detection.md §8.7): "Evidence ->
//! words." Given a fault class and the evidence behind it, [`diagnose`]
//! renders the short message + suggested action a tech sees in the alert
//! detail view (and, for advisories, an auto Notebook entry) — spec's own
//! worked example:
//!
//! > _Ch 12 — HF loss + rising crackle + level drop over 3 min, RF solid:
//! > pattern is consistent with moisture ingress. Swap element at next
//! > opportunity._
//!
//! "v1: a rule table, keyed on (fault class or fusion result, feature
//! evidence) -> message template... deterministic, translatable, testable,
//! works with zero connectivity" (spec/08 §8.7) — hence a pure function, no
//! I/O, no state, exhaustively matched over
//! [`crate::marked_events::FaultClass`]'s full spec/08 §8.1 taxonomy (that
//! module's own doc comment promises this).
//!
//! Scope cuts (spec is normative):
//! - The rule table's *classification* step — turning raw features into a
//!   `FaultClass` guess — is out of scope here; `class` is a parameter, not
//!   computed. In v1 it comes from a tech's manual mark (spec/04 §4.8,
//!   `MarkedEvent::class`); an automatic classifier over `AlertEvent`s is a
//!   later integration, not part of "evidence -> words".
//! - [`DiagnosisEvidence`] carries exactly the two axes spec/08 §8.7 and
//!   §8.3 name as inputs to this layer: the RF-correlation fusion result
//!   ([`LikelyCause`], spec/08 §8.3 — "the score/diagnosis layer", not a new
//!   feature) and a duration (spec's own example narrates "over 3 min").
//!   The full per-tick/1 Hz feature vector ([`crate::marked_events::FeatureSample`])
//!   is *not* threaded through: spec's "~9 classes x a handful of evidence
//!   patterns" describes a small, hand-authored template set, not a
//!   feature-value interpolator, and every fault class's template already
//!   states its own defining signature (spec/08 §8.1's table) as fixed
//!   text — nothing in that text is computed from a feature's magnitude.
//! - Message and evidence-phrase wording is drawn as closely as possible
//!   from spec/08 §8.1's taxonomy table and §8.7's own example (verbatim
//!   for Moisture, spec's only fully-worked template); the other 13
//!   classes' suggested-action text has no spec-literal source and is a
//!   reasonable v0 default, replaceable without a data-model change since
//!   it's plain `String`, not a wire type.

use crate::alerts::LikelyCause;
use crate::marked_events::FaultClass;
use crate::patch::ChannelId;

/// The evidence a diagnosis template narrates, alongside the `FaultClass`
/// itself: spec/08 §8.7's rule-table key is "(fault class ..., feature
/// evidence)" — see this module's doc comment for why that's these two
/// fields specifically.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiagnosisEvidence {
    /// The internal 0-indexed channel id, as fed from `AlertEvent::channel`
    /// / `MarkedEvent::channel`. [`diagnose`] converts this to the
    /// 1-indexed display number ("Ch {channel + 1}") to match the
    /// convention documented in `mictrace-desktop`'s
    /// `build_channel_entries` ("Ids are 0-indexed ... the display name is
    /// 1-indexed for humans") — callers must pass the raw 0-indexed id, not
    /// a pre-converted display number.
    pub channel: ChannelId,
    /// spec/08 §8.3's RF-correlation fusion result. `Unknown` (no
    /// telemetry bound) omits the RF clause entirely rather than asserting
    /// something unverified.
    pub likely_cause: LikelyCause,
    /// How long the pattern was observed, in seconds. Only narrated by
    /// templates whose spec/08 §8.1 signature is itself described as a
    /// trend ("worsening across shows", "gradual", minutes-scale) — the
    /// impulsive/instantaneous classes ignore this field entirely, so
    /// passing an arbitrary value for those is harmless.
    pub duration_s: f32,
}

/// A rendered diagnosis: the short message for the alert detail view, and
/// the suggested action (spec/08 §8.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    pub message: String,
    pub action: String,
}

/// One rule-table row: the fixed template text for a [`FaultClass`], before
/// the per-call evidence (channel, RF clause, duration) is spliced in.
struct Template {
    /// spec/08 §8.1's "Acoustic / data signature" column, condensed to
    /// diagnosis-note prose (verbatim from spec/08 §8.7's own example for
    /// `Moisture`).
    evidence_phrase: &'static str,
    /// Whether this class's signature is itself a trend spec describes in
    /// duration-ish terms ("worsening across shows", "gradual", a
    /// minutes-scale window) — see this module's doc comment.
    narrates_duration: bool,
    /// Fills "pattern is consistent with {..}".
    consistent_with: &'static str,
    action: &'static str,
}

const fn template(class: FaultClass) -> Template {
    match class {
        FaultClass::SolderIntermittent => Template {
            evidence_phrase: "impulsive clicks + micro-dropouts",
            narrates_duration: false,
            consistent_with: "an intermittent solder joint",
            action: "Re-seat or re-solder the connector; flex-test the cable while monitoring \
                     for repeat clicks.",
        },
        FaultClass::CableStrain => Template {
            evidence_phrase: "dropout bursts clustered in time",
            narrates_duration: false,
            consistent_with: "a cable-strain failure",
            action: "Inspect strain relief and cable run for pinch points; replace the cable if \
                     bursts recur under flex.",
        },
        FaultClass::ConnectorOxidation => Template {
            evidence_phrase: "low-level scratchy crackle + HF loss",
            narrates_duration: true,
            consistent_with: "connector oxidation",
            action: "Clean or replace the connector before the next show.",
        },
        FaultClass::LavMicrophonics => Template {
            evidence_phrase: "LF thumps without corresponding speech energy",
            narrates_duration: false,
            consistent_with: "lav cable microphonics",
            action: "Re-dress the cable away from clothing/skin contact and re-tape the \
                     strain-relief loop.",
        },
        FaultClass::LooseCapsule => Template {
            evidence_phrase: "rattle / transient distortion that appears only on loud passages",
            narrates_duration: false,
            consistent_with: "a loose capsule housing",
            action: "Tighten or replace the capsule housing.",
        },
        FaultClass::Moisture => Template {
            evidence_phrase: "HF loss + rising crackle + level drop",
            narrates_duration: true,
            consistent_with: "moisture ingress",
            action: "Swap element at next opportunity.",
        },
        FaultClass::Condensation => Template {
            evidence_phrase: "sudden-onset dense sustained crackle (\"frying bacon\"), HF still \
                               intact",
            narrates_duration: true,
            consistent_with: "condensation",
            action: "Give the mic time in stable, warm air before the next take; condensation \
                     typically clears on its own.",
        },
        FaultClass::RfCompander => Template {
            evidence_phrase: "pumping/breathing coincident with an RF dip",
            narrates_duration: false,
            consistent_with: "RF compander artifacts",
            action: "Check antenna placement and frequency coordination; move the talent out of \
                     the RF fringe.",
        },
        FaultClass::RfHit => Template {
            evidence_phrase: "a full-band impulsive \"splat\" coincident with an RF dip",
            narrates_duration: false,
            consistent_with: "an RF hit",
            action: "Check antenna placement and diversity; consider relocating the receiver.",
        },
        FaultClass::TxLimiter => Template {
            evidence_phrase: "crest-factor collapse at a consistent ceiling below 0 dBFS",
            narrates_duration: false,
            consistent_with: "transmitter limiter engagement (gain advisory, not a fault)",
            action: "Lower the transmitter gain a few dB.",
        },
        FaultClass::SquelchMute => Template {
            evidence_phrase: "an abrupt full mute while the carrier is still present",
            narrates_duration: false,
            consistent_with: "pilot-tone loss / squelch mute",
            action: "Check squelch/pilot settings and receiver pairing.",
        },
        FaultClass::CapsuleAging => Template {
            evidence_phrase: "gradual high-frequency sensitivity decline",
            narrates_duration: true,
            consistent_with: "capsule aging",
            action: "Flag the mic asset for inspection/replacement at the next maintenance \
                     window.",
        },
        FaultClass::DiaphragmFatigue => Template {
            evidence_phrase: "rising distortion with a shifting resonance",
            narrates_duration: true,
            consistent_with: "diaphragm fatigue",
            action: "Flag the mic asset for inspection/replacement at the next maintenance \
                     window.",
        },
        FaultClass::ResonanceDrift => Template {
            evidence_phrase: "the capsule's resonance peak frequency has moved",
            narrates_duration: true,
            consistent_with: "capsule resonance drift",
            action: "Flag the mic asset for inspection/replacement at the next maintenance \
                     window.",
        },
    }
}

/// Renders `duration_s` the way spec/08 §8.7's own example does ("over 3
/// min"): the coarsest unit that keeps the number small, since these
/// timescales range from minutes (moisture) to weeks (capsule aging).
fn format_duration(duration_s: f32) -> String {
    let s = duration_s.max(0.0);
    const MIN: f32 = 60.0;
    const HOUR: f32 = 60.0 * MIN;
    const DAY: f32 = 24.0 * HOUR;
    const WEEK: f32 = 7.0 * DAY;

    if s >= WEEK {
        format!("{:.0} wk", s / WEEK)
    } else if s >= DAY {
        format!("{:.0} d", s / DAY)
    } else if s >= HOUR {
        format!("{:.0} hr", s / HOUR)
    } else if s >= MIN {
        format!("{:.0} min", s / MIN)
    } else {
        format!("{:.0} s", s)
    }
}

/// The RF clause spec's example appends (", RF solid") — omitted entirely
/// when no telemetry is bound (spec/08 §8.3: "No telemetry bound ->
/// `Unknown`").
fn rf_clause(likely_cause: LikelyCause) -> &'static str {
    match likely_cause {
        LikelyCause::Unknown => "",
        LikelyCause::RfLink => ", RF dip coincident",
        LikelyCause::Hardware => ", RF solid",
    }
}

/// Evidence -> words (spec/08 §8.7). Pure, deterministic, and total over
/// [`FaultClass`] — same `(class, evidence)` in always produces the same
/// [`Diagnosis`] out, no I/O, no locale/connectivity dependence.
pub fn diagnose(class: FaultClass, evidence: &DiagnosisEvidence) -> Diagnosis {
    let t = template(class);
    let duration_clause = if t.narrates_duration {
        format!(" over {}", format_duration(evidence.duration_s))
    } else {
        String::new()
    };
    // `evidence.channel` is the internal 0-indexed id; the display name is
    // 1-indexed for humans (matches `mictrace-desktop`'s
    // `build_channel_entries` convention: `format!("Ch {}", i + 1)`).
    // `saturating_add` keeps this safe at the `ChannelId` (u16) max edge.
    let display_channel = evidence.channel.saturating_add(1);
    let message = format!(
        "Ch {} — {}{}{}: pattern is consistent with {}. {}",
        display_channel,
        t.evidence_phrase,
        duration_clause,
        rf_clause(evidence.likely_cause),
        t.consistent_with,
        t.action,
    );
    Diagnosis {
        message,
        action: t.action.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn evidence(
        channel: ChannelId,
        likely_cause: LikelyCause,
        duration_s: f32,
    ) -> DiagnosisEvidence {
        DiagnosisEvidence {
            channel,
            likely_cause,
            duration_s,
        }
    }

    /// spec/08 §8.7's own worked example, reproduced verbatim. `channel`
    /// here is the internal 0-indexed id (11), which `diagnose` must
    /// render as the 1-indexed display number spec's example uses ("Ch
    /// 12") — this also pins the 0-indexed -> 1-indexed conversion.
    #[test]
    fn moisture_matches_spec_8_7_example_verbatim() {
        let d = diagnose(
            FaultClass::Moisture,
            &evidence(11, LikelyCause::Hardware, 180.0),
        );
        assert_eq!(
            d.message,
            "Ch 12 — HF loss + rising crackle + level drop over 3 min, RF solid: pattern is \
             consistent with moisture ingress. Swap element at next opportunity."
        );
        assert_eq!(d.action, "Swap element at next opportunity.");
    }

    #[test]
    fn rf_clause_omitted_when_no_telemetry_bound() {
        let d = diagnose(
            FaultClass::Moisture,
            &evidence(1, LikelyCause::Unknown, 60.0),
        );
        assert!(
            !d.message.contains("RF"),
            "Unknown likely_cause must not assert an RF status: {}",
            d.message
        );
    }

    #[test]
    fn rf_clause_reports_dip_coincident_for_rf_link() {
        let d = diagnose(FaultClass::RfHit, &evidence(3, LikelyCause::RfLink, 0.0));
        assert!(d.message.contains(", RF dip coincident:"), "{}", d.message);
    }

    #[test]
    fn rf_clause_reports_solid_for_hardware() {
        let d = diagnose(
            FaultClass::SolderIntermittent,
            &evidence(3, LikelyCause::Hardware, 0.0),
        );
        assert!(d.message.contains(", RF solid:"), "{}", d.message);
    }

    #[test]
    fn duration_clause_omitted_for_impulsive_classes_regardless_of_duration() {
        let short = diagnose(
            FaultClass::SolderIntermittent,
            &evidence(1, LikelyCause::Unknown, 1.0),
        );
        let long = diagnose(
            FaultClass::SolderIntermittent,
            &evidence(1, LikelyCause::Unknown, 999_999.0),
        );
        assert_eq!(
            short, long,
            "an impulsive-class template must not vary with duration_s"
        );
        assert!(!short.message.contains(" over "));
    }

    #[test]
    fn duration_clause_present_for_trend_classes() {
        let d = diagnose(
            FaultClass::ConnectorOxidation,
            &evidence(5, LikelyCause::Unknown, 3600.0 * 24.0 * 3.0),
        );
        assert!(d.message.contains(" over 3 d:"), "{}", d.message);
    }

    #[test]
    fn format_duration_picks_the_coarsest_unit_that_keeps_the_number_small() {
        assert_eq!(format_duration(45.0), "45 s");
        assert_eq!(format_duration(180.0), "3 min");
        assert_eq!(format_duration(3.0 * 3600.0), "3 hr");
        assert_eq!(format_duration(2.0 * 86_400.0), "2 d");
        assert_eq!(format_duration(3.0 * 7.0 * 86_400.0), "3 wk");
    }

    #[test]
    fn format_duration_clamps_negative_input_to_zero() {
        assert_eq!(format_duration(-5.0), "0 s");
    }

    #[test]
    fn every_fault_class_has_a_distinct_non_empty_template() {
        let mut messages = HashSet::new();
        for class in FaultClass::ALL {
            let d = diagnose(class, &evidence(1, LikelyCause::Unknown, 60.0));
            assert!(!d.message.is_empty());
            assert!(!d.action.is_empty());
            assert!(
                messages.insert(d.message.clone()),
                "duplicate diagnosis message for {class:?}: {}",
                d.message
            );
        }
        assert_eq!(messages.len(), FaultClass::ALL.len());
    }

    #[test]
    fn diagnose_is_pure_same_input_same_output() {
        let e = evidence(7, LikelyCause::RfLink, 42.0);
        let a = diagnose(FaultClass::Condensation, &e);
        let b = diagnose(FaultClass::Condensation, &e);
        assert_eq!(a, b);
    }

    #[test]
    fn tx_limiter_action_mentions_gain() {
        let d = diagnose(
            FaultClass::TxLimiter,
            &evidence(1, LikelyCause::Unknown, 0.0),
        );
        assert!(d.action.to_lowercase().contains("gain"));
        assert!(d.message.contains("gain advisory"));
    }

    #[test]
    fn squelch_mute_names_the_abrupt_mute_signature() {
        let d = diagnose(
            FaultClass::SquelchMute,
            &evidence(1, LikelyCause::Unknown, 0.0),
        );
        assert!(d.message.contains("abrupt full mute"));
    }

    #[test]
    fn rf_hit_and_rf_compander_both_name_their_class_distinctly() {
        let hit = diagnose(FaultClass::RfHit, &evidence(1, LikelyCause::RfLink, 0.0));
        let compander = diagnose(
            FaultClass::RfCompander,
            &evidence(1, LikelyCause::RfLink, 0.0),
        );
        assert!(hit.message.contains("consistent with an RF hit"));
        assert!(compander
            .message
            .contains("consistent with RF compander artifacts"));
        assert_ne!(hit.message, compander.message);
    }
}
