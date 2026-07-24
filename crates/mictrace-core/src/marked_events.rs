//! Manual fault labels — `MarkedEvent` (spec/04-data-model.md §4.8).
//!
//! The tech hears something the detector missed and marks it from the
//! Timeline window (drag-select → "Mark as fault", spec/05 §5.3) — the
//! false-negative label the detector can never produce about itself.
//!
//! Scope cuts (spec is normative; TODO M3.10 covers "creation, mic
//! resolution at mark time, embedded `FeatureSlice` copy; persists in
//! project file" specifically):
//! - `mic: Option<MicAssetId>` resolves from a caller-supplied
//!   `channel -> MicAssetId` snapshot rather than the full `MicAsset`
//!   entity / `Project::channels`: as of M3.10, the real mic inventory
//!   (spec/04 §4.7) hadn't landed yet, so [`MicAssetId`] started life here
//!   as a plain `u32` placeholder (mirroring `crate::alerts`' identical
//!   `GroupId`-placeholder deviation for the not-yet-existing `Group` entity,
//!   M5.9). It now lands in [`crate::mic_inventory`] (M5.7) as the real
//!   `MicAsset`/`ShowFingerprint` data model; this module re-exports that
//!   definition (still a plain `u32`, so no behavior here changes) rather
//!   than defining its own.
//! - `author` / `note`'s [`NotebookEntryId`] are likewise placeholders
//!   (`String`, `u64`): `ClientName` (M4's network/proto layer) and
//!   `Notebook` (M5.11) don't exist in the codebase yet. `author` matches
//!   `crate::alerts`' identical `Acked`/`Dismissed`'s `by: String`
//!   deviation note verbatim.
//! - [`FeatureSlice`] is its own persisted snapshot shape here
//!   (field-for-field matching `mictrace_engine::fd::FdFeatures` +
//!   `FdScore`, spec/02 §2.5, spec/08 §8.2, *plus* the decimator's 1 Hz
//!   level series — `rms_db`/`peak_db` from
//!   `mictrace_engine::decimate::TimelinePoint`, spec/02 §2.7 and spec/08
//!   §8.6's `features.json` series list) rather than reusing those engine
//!   types directly — a project-file-persisted "copy" wants a shape
//!   stable across changes to the live engine struct, and telemetry
//!   (spec/04 §4.5) can't be folded in yet since that binding doesn't land
//!   until M5.1. *Populating* a `FeatureSlice` by sampling a replay ring
//!   over a freshly drag-selected range is UI/host integration (M3.13),
//!   out of scope here: this task is the data model plus the
//!   freeze-at-creation behavior, not the replay read path.
//! - [`FaultClass`] enumerates the spec/08 §8.1 taxonomy table exactly —
//!   v1's fixed set for the Timeline's class picker (spec/05 §5.3), which
//!   M3.11's diagnosis rule table will match on exhaustively. `slug()`
//!   mirrors the free-text convention `mictrace_engine::fixture::Fixture`'s
//!   `class` field already uses for the one slug spec spells out verbatim
//!   (`"solder-intermittent"`, spec/08 §8.9's example `fixture.json`), so a
//!   mark exported as a Stream B fixture (spec/04 §4.8, spec/08 §8.6) can
//!   write the same convention. This is a deliberately different choice
//!   than `Fixture::class`'s own free-text `String` — that module's docs
//!   explain fixtures need an unenumerated, ever-growing set; a tech
//!   picking from a UI list wants a closed enum instead. The other 13
//!   slugs are reasonable short names, not spec-confirmed strings (no
//!   canonical list beyond the one example exists yet).

use std::collections::HashMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

pub use crate::alerts::SampleTime;
pub use crate::patch::ChannelId;

/// spec/04 §4.7's real `MicAsset` entity now lives in
/// [`crate::mic_inventory`] (M5.7) — see this module's doc comment.
pub use crate::mic_inventory::MicAssetId;

/// Assigned by whatever store holds the `MarkedEvent` list — mirrors
/// `crate::alerts::AlertEvent::id`'s plain `u64`.
pub type MarkedEventId = u64;

/// Placeholder for spec/05's `Notebook` entries (lands M5.11) — see this
/// module's doc comment.
pub type NotebookEntryId = u64;

/// Absolute sample-time span (spec/04 §4.8): start.._exclusive_ end, in the
/// same sample clock as [`SampleTime`] — "replay lookup is exact".
pub type SampleRange = Range<SampleTime>;

/// spec/08 §8.1's failure taxonomy, v1's fixed set — see this module's doc
/// comment on `slug()`'s provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FaultClass {
    SolderIntermittent,
    CableStrain,
    ConnectorOxidation,
    LavMicrophonics,
    LooseCapsule,
    Moisture,
    Condensation,
    RfCompander,
    RfHit,
    TxLimiter,
    SquelchMute,
    CapsuleAging,
    DiaphragmFatigue,
    ResonanceDrift,
}

impl FaultClass {
    /// All 14 spec/08 §8.1 taxonomy rows, table order.
    pub const ALL: [FaultClass; 14] = [
        FaultClass::SolderIntermittent,
        FaultClass::CableStrain,
        FaultClass::ConnectorOxidation,
        FaultClass::LavMicrophonics,
        FaultClass::LooseCapsule,
        FaultClass::Moisture,
        FaultClass::Condensation,
        FaultClass::RfCompander,
        FaultClass::RfHit,
        FaultClass::TxLimiter,
        FaultClass::SquelchMute,
        FaultClass::CapsuleAging,
        FaultClass::DiaphragmFatigue,
        FaultClass::ResonanceDrift,
    ];

    /// The taxonomy slug (spec/08 §8.9: "taxonomy slug from §8.1"),
    /// matching `mictrace_engine::fixture::Fixture::class`'s convention.
    pub fn slug(self) -> &'static str {
        match self {
            FaultClass::SolderIntermittent => "solder-intermittent",
            FaultClass::CableStrain => "cable-strain",
            FaultClass::ConnectorOxidation => "connector-oxidation",
            FaultClass::LavMicrophonics => "lav-microphonics",
            FaultClass::LooseCapsule => "loose-housing",
            FaultClass::Moisture => "moisture",
            FaultClass::Condensation => "condensation",
            FaultClass::RfCompander => "rf-compander",
            FaultClass::RfHit => "rf-hits",
            FaultClass::TxLimiter => "tx-limiter",
            FaultClass::SquelchMute => "squelch-mute",
            FaultClass::CapsuleAging => "capsule-aging",
            FaultClass::DiaphragmFatigue => "diaphragm-fatigue",
            FaultClass::ResonanceDrift => "resonance-drift",
        }
    }
}

/// One 1 Hz sample embedded in a [`FeatureSlice`] — field-for-field the
/// same values `mictrace_engine::fd::FdFeatures` + `FdScore` compute per
/// channel (spec/02 §2.5, spec/08 §8.2), plus the decimator's 1 Hz level
/// series (`mictrace_engine::decimate::TimelinePoint`, spec/02 §2.7: "1
/// value/s per channel of: RMS dB, peak dB, FD score"), snapshotted at 1 Hz
/// across a marked range. Both RMS and peak are included — spec/08 §8.6's
/// `*.mtfixture` `features.json` is described as "1 Hz feature + FD-score
/// series", and spec/02 §2.7 spells that series out as RMS dB + peak dB +
/// FD score, so trimming peak would silently drop a spec-listed member.
/// Telemetry (spec/04 §4.5) isn't foldable in yet — see this module's doc
/// comment.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FeatureSample {
    pub at: SampleTime,
    /// `mictrace_engine::decimate::TimelinePoint::rms_db`.
    pub rms_db: f32,
    /// `mictrace_engine::decimate::TimelinePoint::peak_db`.
    pub peak_db: f32,
    /// `mictrace_engine::fd::FdScore::score`, `0.0..=100.0`.
    /// (formerly `scp_score`)
    #[serde(alias = "scp_score")]
    pub fd_score: f32,
    /// `mictrace_engine::fd::FdScore::moisture`.
    pub moisture: bool,
    /// `mictrace_engine::fd::FdFeatures::click_rate`.
    pub click_rate: f32,
    /// `mictrace_engine::fd::FdFeatures::hf_ratio`.
    pub hf_ratio: f32,
    /// `mictrace_engine::fd::FdFeatures::dropout`.
    pub dropout: bool,
    /// `mictrace_engine::fd::FdFeatures::dc_offset`.
    pub dc_offset: f32,
    /// `mictrace_engine::fd::FdFeatures::mute_stuck`.
    pub mute_stuck: bool,
    /// `mictrace_engine::fd::FdFeatures::lf_thump`.
    pub lf_thump: f32,
    /// `mictrace_engine::fd::FdFeatures::click_low`.
    pub click_low: f32,
    /// `mictrace_engine::fd::FdFeatures::rattle`.
    pub rattle: f32,
    /// `mictrace_engine::fd::FdFeatures::env_ceiling`.
    pub env_ceiling: bool,
}

/// "Copy of the 1 Hz feature/telemetry series over the [marked] range —
/// replay rings are transient, marks are not" (spec/04 §4.8).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FeatureSlice {
    pub samples: Vec<FeatureSample>,
}

impl FeatureSlice {
    pub fn new(samples: Vec<FeatureSample>) -> Self {
        Self { samples }
    }
}

impl FromIterator<FeatureSample> for FeatureSlice {
    fn from_iter<T: IntoIterator<Item = FeatureSample>>(iter: T) -> Self {
        Self {
            samples: iter.into_iter().collect(),
        }
    }
}

/// spec/04 §4.8.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkedEvent {
    pub id: MarkedEventId,
    pub channel: ChannelId,
    /// Resolved from `channel`'s mic link at [`MarkedEvent::create`] time —
    /// frozen into the event so a later re-patch never rewrites history
    /// (spec/04 §4.8).
    pub mic: Option<MicAssetId>,
    pub range: SampleRange,
    /// Taxonomy class, or `None` ("just bad") — spec/04 §4.8.
    pub class: Option<FaultClass>,
    pub features: FeatureSlice,
    pub author: String,
    pub at: SampleTime,
    pub note: Option<NotebookEntryId>,
}

impl MarkedEvent {
    /// Creates a new marked event, resolving `mic` from `channel`'s entry
    /// in `mic_links` *right now* — spec/04 §4.8: "resolved from the
    /// channel's `mic_link` AT MARK TIME, so later re-patching never
    /// rewrites history". `mic_links` is a snapshot the caller reads off
    /// the current patch/channel state (in v1, in tests, a plain map);
    /// nothing here keeps a reference to it, so mutating the caller's map
    /// after this call can never retroactively change an already-created
    /// event's `mic`. `note` starts `None` — Notebook linkage (M5.11) is
    /// attached later, not at creation.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        id: MarkedEventId,
        channel: ChannelId,
        range: SampleRange,
        class: Option<FaultClass>,
        features: FeatureSlice,
        author: String,
        at: SampleTime,
        mic_links: &HashMap<ChannelId, MicAssetId>,
    ) -> Self {
        Self {
            id,
            channel,
            mic: mic_links.get(&channel).copied(),
            range,
            class,
            features,
            author,
            at,
            note: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn sample(at: SampleTime, fd_score: f32) -> FeatureSample {
        FeatureSample {
            at,
            rms_db: -20.0,
            peak_db: -12.0,
            fd_score,
            moisture: false,
            click_rate: 0.0,
            hf_ratio: 0.5,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        }
    }

    /// Marked events reach disk via show files; pre-rename ones used
    /// `scp_score` on the wire, so that name must keep deserializing.
    #[test]
    fn feature_sample_deserializes_pre_rename_scp_score_field() {
        let json = r#"{"at":1000,"rms_db":-20.0,"peak_db":-12.0,"scp_score":42.5,
            "moisture":false,"click_rate":0.0,"hf_ratio":0.5,"dropout":false,
            "dc_offset":0.0,"mute_stuck":false,"lf_thump":0.0,"click_low":0.0,
            "rattle":0.0,"env_ceiling":false}"#;
        let sample: FeatureSample =
            serde_json::from_str(json).expect("old-name scp_score JSON must still deserialize");
        assert_eq!(sample.fd_score, 42.5);
    }

    #[test]
    fn create_resolves_mic_from_current_link() {
        let mut links = HashMap::new();
        links.insert(3u16, 7u32);
        let event = MarkedEvent::create(
            1,
            3,
            1_000..2_000,
            None,
            FeatureSlice::default(),
            "tech1".into(),
            1_500,
            &links,
        );
        assert_eq!(event.mic, Some(7));
        assert_eq!(event.channel, 3);
        assert_eq!(event.note, None);
    }

    #[test]
    fn create_leaves_mic_none_when_channel_unlinked() {
        let links = HashMap::new();
        let event = MarkedEvent::create(
            1,
            9,
            0..100,
            None,
            FeatureSlice::default(),
            "tech1".into(),
            50,
            &links,
        );
        assert_eq!(event.mic, None);
    }

    /// The spec's core invariant: mic resolution happens once, at mark
    /// time. A re-patch (the caller's map changing) after the event exists
    /// must never rewrite the mic already recorded on it.
    #[test]
    fn mic_resolution_is_frozen_at_mark_time() {
        let mut links = HashMap::new();
        links.insert(3u16, 7u32);
        let event = MarkedEvent::create(
            1,
            3,
            0..100,
            None,
            FeatureSlice::default(),
            "tech1".into(),
            0,
            &links,
        );
        assert_eq!(event.mic, Some(7));

        // Simulate re-patching mic 99 onto channel 3 after the mark.
        links.insert(3u16, 99u32);
        assert_eq!(
            event.mic,
            Some(7),
            "re-patching after the mark must not rewrite the already-created event"
        );

        // A brand-new mark made after the re-patch resolves the new mic.
        let later = MarkedEvent::create(
            2,
            3,
            100..200,
            None,
            FeatureSlice::default(),
            "tech1".into(),
            150,
            &links,
        );
        assert_eq!(later.mic, Some(99));
    }

    #[test]
    fn feature_slice_embeds_exact_copy() {
        let samples = vec![sample(1_000, 12.0), sample(1_048_000, 45.0)];
        let slice = FeatureSlice::new(samples.clone());
        let event = MarkedEvent::create(
            1,
            0,
            1_000..1_048_000,
            Some(FaultClass::Moisture),
            slice.clone(),
            "tech1".into(),
            1_048_000,
            &HashMap::new(),
        );
        assert_eq!(event.features, slice);
        assert_eq!(event.features.samples, samples);
    }

    #[test]
    fn fault_class_slugs_are_unique_and_match_spec_example() {
        assert_eq!(FaultClass::SolderIntermittent.slug(), "solder-intermittent");

        let mut seen = HashSet::new();
        for class in FaultClass::ALL {
            assert!(
                seen.insert(class.slug()),
                "duplicate slug: {}",
                class.slug()
            );
        }
        assert_eq!(seen.len(), FaultClass::ALL.len());
    }

    #[test]
    fn serde_round_trip_preserves_everything() {
        let mut links = HashMap::new();
        links.insert(5u16, 42u32);
        let event = MarkedEvent::create(
            9,
            5,
            48_000..96_000,
            Some(FaultClass::RfHit),
            FeatureSlice::new(vec![sample(48_000, 80.0)]),
            "tech2".into(),
            60_000,
            &links,
        );
        let mut event = event;
        event.note = Some(123);

        let json = serde_json::to_string(&event).expect("serialize");
        let restored: MarkedEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(event, restored);
    }

    #[test]
    fn class_none_round_trips_as_just_bad() {
        let event = MarkedEvent::create(
            1,
            0,
            0..1,
            None,
            FeatureSlice::default(),
            "tech1".into(),
            0,
            &HashMap::new(),
        );
        let json = serde_json::to_string(&event).expect("serialize");
        let restored: MarkedEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.class, None);
    }
}
