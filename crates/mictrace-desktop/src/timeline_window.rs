//! Timeline Window (spec/05-desktop-ui.md §5.3, TODO M3.13): the per-channel
//! deferred viewport's drag-select state (export range / mark-as-fault form)
//! plus the pure feature-sampling logic behind a mark's embedded
//! `FeatureSlice`. The window's level-lane waveform painting itself, and the
//! click-to-scrub path, already existed (M2's "Timeline Window, scoped for
//! M2 to just the audio lane" — see `app.rs::show_waveform_windows`'s doc
//! comment) and stay there; this module is the *new* M3.13 surface: drag-
//! select geometry lives on top of it (`crate::viewmodel::drag_select_range`),
//! and this module owns the state that geometry produces plus what it's for.
//!
//! Scope cuts (spec is normative):
//! - The FD lane (spec/05 §5.3 item 2) now plots a real per-channel score
//!   series (TODO M3.15 wired FD fusion into `engine_thread.rs`'s tick
//!   loop and published it through `LatestTimeline`) — `app.rs` paints it
//!   with `crate::viewmodel::fd_amplitudes`/`fd_score_fraction`, closing
//!   the M3.5-M3.7/M3.9-M3.13 "no live score series yet" cut those tasks'
//!   own doc comments carried.
//! - The RF A/RF B lane (spec/05 §5.3 item 3) needs telemetry (spec/04 §4.5,
//!   M5.1) that doesn't exist anywhere in this codebase yet; TODO M3.13's own
//!   task line only asks for the level + FD lanes, so this is in line with
//!   scope, not a cut made unilaterally here.
//! - `FeatureSample`'s FD-derived fields (`fd_score`, `moisture`,
//!   `click_rate`, `hf_ratio`, `dropout`, `dc_offset`, `mute_stuck`,
//!   `lf_thump`, `click_low`, `rattle`, `env_ceiling`) still sample as
//!   neutral placeholders (`0.0`/`false`) in [`feature_samples_from_pcm`] —
//!   a live 1 Hz score series exists now (see above), but that function
//!   builds a mark's embedded slice from an arbitrary drag-selected range of
//!   *raw replay PCM*, which doesn't line up with the decimator's own
//!   absolute 1-second point boundaries unless the range happens to start
//!   exactly on one; joining the two is a distinct alignment problem this
//!   task's own scope ("the 1 Hz timeline series + card FD sparkline")
//!   doesn't cover, so it stays cut. Only `rms_db`/`peak_db` (spec/02 §2.7's
//!   decimator-owned level series) are real, computed straight from the
//!   replay ring's own samples with the identical RMS/peak math
//!   `mictrace_engine::decimate::ChannelDecimator` uses.
//! - The Timeline window's header (spec/05 §5.3: actor photo, role, mic-asset
//!   chip, notebook note) needs `ActorProfile`/`Notebook` entities that still
//!   don't exist in this codebase (M5.11) — the window keeps M1/M2's plain
//!   channel-name heading for the actor/role/note pieces. The mic-asset chip
//!   itself now lands (M5.8, `crate::mic_asset_view`) since `MicAsset`
//!   landed in M5.7 — see that module's own doc comment for the chip/history
//!   view and why it's server-mode only.
//! - A marker pin's own [Contribute…] action (spec/05 §5.3's last sentence)
//!   is out of scope for the same reason `alerts_panel.rs` already cut it:
//!   the fixture-export dialog it opens is M5.14.

use std::ops::Range;

use mictrace_core::marked_events::{FaultClass, FeatureSample};
use mictrace_engine::replay::i16_to_f32;

use crate::mic_asset_view::MicLinkForm;
use crate::viewmodel::amplitude_to_db;

/// Per-channel Timeline window drag-select + mark-as-fault form state
/// (spec/05 §5.3), keyed by channel in `app.rs`'s
/// `Arc<Mutex<HashMap<u32, TimelineDragState>>>` — the deferred viewport
/// closure can't hold `&mut self` state directly (same constraint every
/// other per-channel Timeline piece works around, see
/// `app.rs::show_waveform_windows`'s doc comment), so this lives behind that
/// shared lock and is read/written fresh each repaint.
#[derive(Debug, Clone, Default)]
pub struct TimelineDragState {
    /// Fraction (0=left/1=right of the plot) the drag gesture started at,
    /// `Some` only while a drag is actively in progress on this channel's
    /// plot. Distinct from `selection`: this is the *live* in-progress
    /// gesture, `selection` is what it committed to on release.
    pub drag_start_frac: Option<f32>,
    /// Where the pointer currently is mid-drag — kept alongside
    /// `drag_start_frac` (rather than re-reading `interact_pointer_pos()` on
    /// the release frame) so the live selection band painted every dragged
    /// frame and the range finalized on release use the exact same last-seen
    /// position.
    pub drag_current_frac: Option<f32>,
    /// The committed drag-select range (spec/05 §5.3), in absolute samples —
    /// `Some` once a drag completes, cleared after an export/mark action (or
    /// an explicit "Clear selection" click) resolves it.
    pub selection: Option<Range<u64>>,
    pub mark_form: MarkForm,
    /// The header's mic-asset chip menu's create-new-asset draft (spec/05
    /// §5.3, M5.8) — see `crate::mic_asset_view::MicLinkForm`'s own doc
    /// comment for why it rides along on this per-channel state rather than
    /// its own map.
    pub mic_link_form: MicLinkForm,
    /// The header's `[Add note]` composer's draft text (spec/05 §5.3, TODO
    /// M5.11) — same "rides along on this per-channel state rather than its
    /// own map" shape as `mic_link_form`.
    pub note_draft: String,
}

/// The drag-select toolbar's "Mark as fault" sub-form (spec/05 §5.3: "pops a
/// fault-class picker ... and an optional note"). The note half of that spec
/// sentence has nowhere to go yet: `MarkedEvent::note` is a `NotebookEntryId`
/// (a foreign key, spec/04 §4.8), not free text — `mictrace_core::
/// marked_events`'s own doc comment is explicit that "Notebook linkage
/// (M5.11) is attached later, not at creation", and there's no `Notebook`
/// entity anywhere in this codebase yet to attach one to. Rather than paint a
/// text box whose contents would silently vanish on submit, this form only
/// offers the class picker until M5.11 gives a note somewhere real to land.
#[derive(Debug, Clone, Default)]
pub struct MarkForm {
    pub open: bool,
    /// `None` is spec's explicit "plus 'unclassified'" option, not merely
    /// "not yet chosen" — the form defaults here, and submitting with it
    /// still creates a valid mark (`MarkedEvent::class: None`, M3.10).
    pub class: Option<FaultClass>,
}

impl MarkForm {
    /// Resets to a fresh, unopened form — called once a mark is actually
    /// created (or the form is cancelled) so the next drag-select on this
    /// channel doesn't start pre-filled with the last one's class.
    pub fn reset(&mut self) {
        *self = MarkForm::default();
    }
}

/// Display label for the class picker (spec/05 §5.3's "plus 'unclassified'"
/// option alongside the spec/08 §8.1 taxonomy). Not [`FaultClass`]'s own
/// `slug()` (that's the machine-facing fixture-export convention,
/// `mictrace_core::marked_events`'s doc comment) — this is the human-facing
/// combo-box text, so it reads as "Solder Intermittent" rather than
/// "solder-intermittent".
pub fn fault_class_label(class: Option<FaultClass>) -> &'static str {
    match class {
        None => "Unclassified",
        Some(FaultClass::SolderIntermittent) => "Solder intermittent",
        Some(FaultClass::CableStrain) => "Cable strain",
        Some(FaultClass::ConnectorOxidation) => "Connector oxidation",
        Some(FaultClass::LavMicrophonics) => "Lav microphonics",
        Some(FaultClass::LooseCapsule) => "Loose capsule",
        Some(FaultClass::Moisture) => "Moisture",
        Some(FaultClass::Condensation) => "Condensation",
        Some(FaultClass::RfCompander) => "RF compander",
        Some(FaultClass::RfHit) => "RF hit",
        Some(FaultClass::TxLimiter) => "TX limiter",
        Some(FaultClass::SquelchMute) => "Squelch mute",
        Some(FaultClass::CapsuleAging) => "Capsule aging",
        Some(FaultClass::DiaphragmFatigue) => "Diaphragm fatigue",
        Some(FaultClass::ResonanceDrift) => "Resonance drift",
    }
}

/// All picker options in display order: "Unclassified" first (spec/05 §5.3
/// lists it as an addition to the taxonomy, not a member of it), then
/// [`FaultClass::ALL`]'s spec/08 §8.1 table order.
pub fn fault_class_options() -> impl Iterator<Item = Option<FaultClass>> {
    std::iter::once(None).chain(FaultClass::ALL.into_iter().map(Some))
}

/// Builds a marked event's embedded `FeatureSlice` samples (spec/04 §4.8:
/// "copy of the 1 Hz feature/telemetry series over the range — replay rings
/// are transient, marks are not") straight from `pcm` — raw i16 replay
/// samples for exactly the marked range, in order, as read via
/// `ReplayReader::read_at` (the caller's job; this function is pure so it's
/// testable without a live ring). `range_start` is `pcm[0]`'s absolute
/// sample time.
///
/// Chunks `pcm` into `sample_rate`-sized (1 s) buckets — same convention as
/// `mictrace_engine::decimate::ChannelDecimator`'s timeline points, "point i
/// covers second i" — computing RMS/peak with the identical math that
/// decimator uses (`sqrt(mean(sample^2))`, floored dBFS). A trailing partial
/// second (the range doesn't evenly divide) still yields one shorter final
/// sample rather than being dropped, so a mark's slice always covers the
/// *entire* requested range, not just its whole-second prefix. Empty `pcm`
/// yields an empty `Vec` (a range that aged out of the replay ring by mark
/// time — the caller's job to reject before offering "Create mark", but this
/// stays total rather than panicking either way).
///
/// FD-derived fields sample as neutral placeholders — see this module's doc
/// comment for why (a live 1 Hz score series exists as of TODO M3.15, but
/// this function samples raw replay PCM, not that series, and joining the
/// two is a distinct alignment problem left uncut here).
pub fn feature_samples_from_pcm(
    pcm: &[i16],
    range_start: u64,
    sample_rate: u32,
) -> Vec<FeatureSample> {
    let samples_per_point = usize::try_from(sample_rate).unwrap_or(1).max(1);
    let mut out = Vec::with_capacity(pcm.len() / samples_per_point + 1);
    let mut chunk_start = range_start;
    for chunk in pcm.chunks(samples_per_point) {
        let mut sum_sq = 0.0f64;
        let mut peak = 0.0f32;
        for &raw in chunk {
            let s = i16_to_f32(raw);
            sum_sq += f64::from(s) * f64::from(s);
            peak = peak.max(s.abs());
        }
        let rms = (sum_sq / chunk.len().max(1) as f64).sqrt() as f32;
        out.push(FeatureSample {
            at: chunk_start,
            rms_db: amplitude_to_db(rms),
            peak_db: amplitude_to_db(peak),
            fd_score: 0.0,
            moisture: false,
            click_rate: 0.0,
            hf_ratio: 0.0,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        });
        chunk_start += chunk.len() as u64;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(values: &[f32]) -> Vec<i16> {
        values
            .iter()
            .map(|&v| mictrace_engine::replay::f32_to_i16(v))
            .collect()
    }

    #[test]
    fn feature_samples_from_pcm_is_empty_for_empty_input() {
        assert!(feature_samples_from_pcm(&[], 1_000, 48_000).is_empty());
    }

    #[test]
    fn feature_samples_from_pcm_chunks_into_one_second_buckets() {
        // 2.5 s at a tiny "sample rate" of 4 Hz for a readable test: 10
        // samples -> chunks of 4, 4, 2.
        let pcm = samples(&[0.0; 10]);
        let out = feature_samples_from_pcm(&pcm, 1_000, 4);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].at, 1_000);
        assert_eq!(out[1].at, 1_004);
        assert_eq!(out[2].at, 1_008); // trailing partial second still emitted
    }

    #[test]
    fn feature_samples_from_pcm_computes_rms_and_peak_like_the_decimator() {
        // A full-scale square-ish wave: RMS and peak should both land near
        // full scale (i16 quantization keeps this approximate, not exact).
        let pcm = samples(&[1.0, -1.0, 1.0, -1.0]);
        let out = feature_samples_from_pcm(&pcm, 0, 4);
        assert_eq!(out.len(), 1);
        assert!(
            out[0].rms_db > -0.5,
            "full-scale alternating wave should read near 0 dBFS RMS, got {}",
            out[0].rms_db
        );
        assert!(
            out[0].peak_db > -0.5,
            "full-scale wave should read near 0 dBFS peak, got {}",
            out[0].peak_db
        );
    }

    #[test]
    fn feature_samples_from_pcm_floors_silence() {
        let pcm = samples(&[0.0; 8]);
        let out = feature_samples_from_pcm(&pcm, 0, 8);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rms_db, amplitude_to_db(0.0));
        assert_eq!(out[0].peak_db, amplitude_to_db(0.0));
    }

    #[test]
    fn feature_samples_from_pcm_defaults_fd_fields_as_neutral_placeholders() {
        let pcm = samples(&[0.5; 4]);
        let out = feature_samples_from_pcm(&pcm, 0, 4);
        assert_eq!(out[0].fd_score, 0.0);
        assert!(!out[0].moisture);
        assert!(!out[0].dropout);
        assert!(!out[0].mute_stuck);
        assert!(!out[0].env_ceiling);
    }

    #[test]
    fn fault_class_label_covers_unclassified_and_the_spec_example() {
        assert_eq!(fault_class_label(None), "Unclassified");
        assert_eq!(fault_class_label(Some(FaultClass::Moisture)), "Moisture");
    }

    #[test]
    fn fault_class_options_starts_with_unclassified_then_the_full_taxonomy() {
        let options: Vec<_> = fault_class_options().collect();
        assert_eq!(options.len(), FaultClass::ALL.len() + 1);
        assert_eq!(options[0], None);
        assert_eq!(&options[1..], FaultClass::ALL.map(Some));
    }

    #[test]
    fn mark_form_reset_clears_a_filled_form() {
        let mut form = MarkForm {
            open: true,
            class: Some(FaultClass::RfHit),
        };
        form.reset();
        assert!(!form.open);
        assert_eq!(form.class, None);
    }
}
