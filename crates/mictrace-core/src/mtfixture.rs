//! `*.mtfixture` contribution bundles (spec/08-fault-detection.md §8.6,
//! TODO M5.14): the consent-gated export format that lets a tech hand a
//! real fault recording (or just its feature series) to the
//! `mictrace-fixtures` corpus, without the app ever uploading anything
//! itself ("the app never uploads anything, ever... a manual, deliberate,
//! consent-gated export to disk").
//!
//! This module is the pure/testable half: manifest schema, the consent
//! state machine, PII stripping, and bundle (de)serialization to/from a
//! `.mtfixture` file's bytes (a stored-only zip, [`crate::zip_store`]).
//! `mictrace-desktop`'s `contribute_dialog` module is the thin UI half that
//! gathers live session data (an alert or mark's channel/mic/features/
//! telemetry/audio) and drives this state machine; `xtask fixture import`
//! is the other consumer, turning an already-built bundle into corpus
//! layout.
//!
//! ## The rights problem (spec/08 §8.6)
//!
//! Contributions split into two streams:
//! - **Stream A — full-audio fixtures**: the exported clip's raw audio
//!   (`audio.wav`) rides along. Only safe from rights-cleared sources (bench
//!   recordings, mic checks) — never implied safe just because the export
//!   button exists.
//! - **Stream B — feature-only bundles** (the *default*): the 1 Hz feature
//!   series, RF/telemetry context, and the tech's verdict, but **no raw
//!   audio** — safe from live shows since it can't reconstruct speech.
//!
//! Including audio (Stream A) requires, in order: an explicit opt-in, a
//! listen-through of the *exact* exported clip, and an affirmative rights
//! checkbox — see [`ConsentState`].
//!
//! Channel names, actor names/photos, and notebook text are stripped
//! automatically — see [`ChannelContext`]/[`sanitize_mic`], the one choke
//! point identity-bearing session data passes through on its way into a
//! bundle.
//!
//! ## Deviations / documented scope cuts
//! - `telemetry.json` is "RF A/B, quality, battery, carrier over the same
//!   window" per spec, but there's no sample-time-correlated telemetry
//!   history anywhere in the codebase yet (`mictrace-desktop::
//!   telemetry_history::TelemetryHistory` is a wall-clock-`Instant`-keyed
//!   ring with no shared clock against the audio sample domain, and it
//!   doesn't carry `battery`/`carrier` at all — see that module's doc
//!   comment). `Bundle::build`'s `telemetry` parameter therefore holds at
//!   most a single "current reading" [`TelemetryEntry`] (`t_s: 0.0`) when a
//!   channel has a bound telemetry source, not a real 1 Hz series —
//!   building the sample-time/wall-clock correlation this would properly
//!   need is a follow-up, not part of this task.

use crate::alerts::{AlertKind, AlertStatus};
use crate::marked_events::FeatureSample;

/// The only bundle `schema_ver` this build writes/accepts.
pub const SCHEMA_VER: u32 = 1;

/// spec/08 §8.6's two contribution streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Stream {
    /// Full-audio fixture: `audio.wav` is present.
    A,
    /// Feature-only bundle (the default): no raw audio.
    B,
}

/// `manifest.json`'s `source` field: "alert (kind + ack/dismiss verdict) |
/// manual mark" (spec/08 §8.6). `verdict` deliberately carries only the
/// coarse Active/Acked/Dismissed/Cleared label, never `AlertStatus::{Acked,
/// Dismissed}`'s own `by: String` operator name — that name is exactly the
/// kind of identity-bearing free text spec/08 §8.6's "channel names, actor
/// names/photos, and notebook text are stripped" list is guarding against,
/// even though it isn't spelled out by name in that list.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    Alert { alert_kind: String, verdict: String },
    Mark,
}

/// "alert (kind + ack/dismiss verdict)" (spec/08 §8.6) — the coarse
/// lifecycle label only, never `AlertStatus`'s own `by` operator name (see
/// [`Source`]'s doc comment).
pub fn verdict_string(status: &AlertStatus) -> &'static str {
    match status {
        AlertStatus::Active => "active",
        AlertStatus::Acked { .. } => "acked",
        AlertStatus::Dismissed { .. } => "dismissed",
        AlertStatus::Cleared => "cleared",
    }
}

pub fn source_from_alert(kind: AlertKind, status: &AlertStatus) -> Source {
    Source::Alert {
        alert_kind: format!("{kind:?}"),
        verdict: verdict_string(status).to_string(),
    }
}

pub fn source_from_mark() -> Source {
    Source::Mark
}

/// `manifest.json` (spec/08 §8.6). Field-for-field match of the spec's
/// listed contents: `schema_ver, app_ver, stream, source, fault class, mic
/// kind (free text), sample rate, license grant, contributor handle
/// (optional)`. Deliberately has no field capable of carrying a channel
/// name, actor name, or notebook text — PII stripping here is structural,
/// not a redaction step that could be forgotten.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    pub schema_ver: u32,
    pub app_ver: String,
    pub stream: Stream,
    pub source: Source,
    /// Taxonomy slug (`mictrace_core::marked_events::FaultClass::slug`),
    /// e.g. `"solder-intermittent"` — `None` for an alert (nothing
    /// classifies a live alert's `FaultClass` automatically, spec/08's own
    /// gap; only a human-supplied `MarkedEvent` carries one).
    pub fault_class: Option<String>,
    /// Free-text mic model, e.g. `"DPA 4061"` — not identity-bearing (spec
    /// example, §8.9's own `fixture.json`).
    pub mic: String,
    pub sample_rate: u32,
    /// License grant, e.g. `"CC0"` or `"CC-BY-4.0"` (spec/08 §8.6).
    pub license: String,
    /// Contributor handle, opt-in free text the tech types into the export
    /// dialog itself — not read from any session/identity state, so
    /// there's nothing to strip here.
    pub contributor: Option<String>,
    /// Where the fault actually manifests *inside* the exported clip, in
    /// seconds from the clip's own start — spec/08 §8.9's `regions`, carried
    /// through so `cargo xtask fixture import` can write a real annotation
    /// instead of falling back to "the whole clip is the fault".
    ///
    /// Sourced from the `MarkedEvent`s the exporting tech already dropped on
    /// the range (spec/04 §4.8), which is what makes the clip's generous
    /// clean lead-in/lead-out meaningful: §8.9 wants the negative context
    /// *inside* a positive file, and that only works if the positive part is
    /// bounded. Empty is legal and means exactly "unannotated" — bundles
    /// written before this field existed deserialize that way
    /// (`serde(default)`, so no `SCHEMA_VER` bump: an older bundle still
    /// imports, it just imports as unannotated the way it always did).
    #[serde(default)]
    pub regions: Vec<FaultRegion>,
}

/// One labeled fault span inside an exported clip, in seconds from the start
/// of that clip — the bundle-side mirror of `mictrace_engine::fixture::
/// Region` (which this crate can't depend on: `mictrace-core` sits above
/// `mictrace-engine`, but the bundle format is `mictrace-proto`-adjacent
/// wire data, not engine data, and `xtask` is where the two meet).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FaultRegion {
    pub start_s: f64,
    pub end_s: f64,
}

/// One RF/telemetry sample in `telemetry.json` — "RF A/B, quality, battery,
/// carrier" (spec/08 §8.6). See this module's doc comment for why, in this
/// build, [`Bundle::build`] only ever supplies at most one of these (a
/// "current reading" snapshot, not a real sample-time-correlated series).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TelemetryEntry {
    pub t_s: f64,
    pub rf_a_dbm: Option<i16>,
    pub rf_b_dbm: Option<i16>,
    pub quality: Option<u8>,
    pub battery: Option<u8>,
    pub carrier: bool,
}

/// Everything the desktop has on hand about an alert/mark's channel before
/// PII stripping (spec/08 §8.6: "channel names, actor names/photos, and
/// notebook text are stripped automatically — they never enter a bundle").
/// This is the single choke point identity-bearing fields pass through on
/// their way toward a `.mtfixture` bundle; [`sanitize_mic`] is the only
/// thing allowed to read it, and it only ever returns the mic model.
pub struct ChannelContext<'a> {
    pub channel_name: &'a str,
    pub actor_name: Option<&'a str>,
    pub note_text: Option<&'a str>,
    pub mic_model: Option<&'a str>,
}

/// Strips everything but the mic model — the only field from a channel's
/// live session state that's safe to carry into a bundle. A free-text mic
/// model like `"DPA 4061"` isn't identity-bearing; channel names, actor
/// names, and notebook text are, and this function's return type has no
/// room for any of them.
pub fn sanitize_mic(ctx: &ChannelContext<'_>) -> String {
    ctx.mic_model
        .map(str::to_string)
        .unwrap_or_else(|| "unknown".to_string())
}

/// A complete WAV file's bytes (44-byte canonical header + little-endian
/// `i16` samples verbatim, mono PCM) — hand-rolled rather than reused from
/// `mictrace_engine::replay`'s identical `wav_header` (`pub(crate)` to that
/// crate) or `mictrace-desktop::app`'s own private copy (built for the
/// unrelated client-mode replay-export path). Same small-helper-duplication
/// precedent `app.rs`'s `wav_bytes_from_i16_mono` doc comment already
/// documents for this exact byte layout. `data_bytes` saturates at
/// `u32::MAX` rather than panicking on overflow (unreachable in practice —
/// the largest single export, a 65 s FD capture, is a few MB).
pub fn wav_bytes_from_i16_mono(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = u32::try_from(samples.len().saturating_mul(2)).unwrap_or(u32::MAX);
    let byte_rate = sample_rate.saturating_mul(2);
    let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
    bytes.extend_from_slice(&16u16.to_le_bytes()); // bits/sample
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum MtFixtureError {
    // `zip_store` (and its `ZipError`) is a private module — held here as
    // a formatted `String` rather than `#[from] zip_store::ZipError`
    // directly, so this public error type never leaks a private module's
    // type through its own public interface.
    #[error("zip container: {0}")]
    Zip(String),
    #[error("manifest.json missing from bundle")]
    MissingManifest,
    #[error("manifest.json is malformed: {0}")]
    MalformedManifest(String),
    #[error("manifest.json has unsupported schema_ver {found} (this build supports {SCHEMA_VER})")]
    UnsupportedSchemaVer { found: u32 },
    #[error("features.json missing from bundle")]
    MissingFeatures,
    #[error("features.json is malformed: {0}")]
    MalformedFeatures(String),
    #[error("telemetry.json is malformed: {0}")]
    MalformedTelemetry(String),
    #[error("stream A (full-audio) bundle is missing audio.wav")]
    StreamARequiresAudio,
    #[error("stream B (feature-only) bundle must not include audio.wav")]
    StreamBForbidsAudio,
}

/// A parsed (or about-to-be-written) `.mtfixture` bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct Bundle {
    pub manifest: Manifest,
    /// `features.json`'s "1 Hz feature + FD-score series" — reuses
    /// `MarkedEvent`'s own embedded-slice sample type verbatim rather than
    /// inventing a parallel one (a mark's `FeatureSlice::samples` *is*
    /// exactly this list; an alert's is sampled fresh off the replay ring
    /// through the same `sample_feature_slice` helper the Timeline's own
    /// mark-creation flow already uses).
    pub features: Vec<FeatureSample>,
    /// `telemetry.json`, present only "if bound" (spec/08 §8.6) — empty
    /// when the channel has no bound telemetry source.
    pub telemetry: Vec<TelemetryEntry>,
    /// `audio.wav`'s complete file bytes, Stream A only.
    pub audio_wav: Option<Vec<u8>>,
}

/// Inputs to [`Bundle::build`] — the fields a caller assembles from live
/// session state (already PII-stripped: `mic` should already have passed
/// through [`sanitize_mic`]) plus the sampled feature/telemetry/audio data.
pub struct BuildParams {
    pub stream: Stream,
    pub source: Source,
    pub fault_class: Option<String>,
    pub mic: String,
    pub sample_rate: u32,
    pub license: String,
    pub contributor: Option<String>,
    pub app_ver: String,
    pub features: Vec<FeatureSample>,
    pub telemetry: Vec<TelemetryEntry>,
    /// See [`Manifest::regions`] — clip-relative seconds, empty for an
    /// unannotated clip.
    pub regions: Vec<FaultRegion>,
    /// Raw `i16` PCM for Stream A; must be `None` for Stream B and
    /// non-empty `Some` for Stream A — [`Bundle::build`] enforces this
    /// rather than silently reinterpreting a mismatch.
    pub audio_i16: Option<Vec<i16>>,
}

impl Bundle {
    /// Builds a bundle, enforcing the one invariant spec/08 §8.6 states
    /// outright: audio rides along iff (and only if) the stream is A.
    pub fn build(params: BuildParams) -> Result<Self, MtFixtureError> {
        let audio_wav = match (params.stream, params.audio_i16) {
            (Stream::A, Some(samples)) if !samples.is_empty() => {
                Some(wav_bytes_from_i16_mono(params.sample_rate, &samples))
            }
            (Stream::A, _) => return Err(MtFixtureError::StreamARequiresAudio),
            (Stream::B, None) => None,
            (Stream::B, Some(_)) => return Err(MtFixtureError::StreamBForbidsAudio),
        };
        Ok(Bundle {
            manifest: Manifest {
                schema_ver: SCHEMA_VER,
                app_ver: params.app_ver,
                stream: params.stream,
                source: params.source,
                fault_class: params.fault_class,
                mic: params.mic,
                sample_rate: params.sample_rate,
                license: params.license,
                contributor: params.contributor,
                regions: params.regions,
            },
            features: params.features,
            telemetry: params.telemetry,
            audio_wav,
        })
    }

    /// Serializes to a complete `.mtfixture` file's bytes (a stored-only
    /// zip, [`crate::zip_store::pack`]). `telemetry.json` is omitted
    /// entirely when empty ("if bound", spec/08 §8.6) rather than written
    /// as an empty array.
    pub fn to_bytes(&self) -> Vec<u8> {
        let manifest_json =
            serde_json::to_vec_pretty(&self.manifest).expect("Manifest serialization is total");
        let features_json =
            serde_json::to_vec_pretty(&self.features).expect("Vec<FeatureSample> is total");
        let mut entries: Vec<(&str, &[u8])> = vec![
            ("manifest.json", &manifest_json),
            ("features.json", &features_json),
        ];
        let telemetry_json;
        if !self.telemetry.is_empty() {
            telemetry_json =
                serde_json::to_vec_pretty(&self.telemetry).expect("Vec<TelemetryEntry> is total");
            entries.push(("telemetry.json", &telemetry_json));
        }
        if let Some(audio) = &self.audio_wav {
            entries.push(("audio.wav", audio));
        }
        crate::zip_store::pack(&entries)
    }

    /// Parses and structurally validates a `.mtfixture` file's bytes:
    /// unzips, requires `manifest.json` (correct `schema_ver`) and
    /// `features.json`, and enforces the same Stream A/B ↔ audio-presence
    /// invariant [`Bundle::build`] does on the way in.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MtFixtureError> {
        let entries =
            crate::zip_store::unpack(bytes).map_err(|e| MtFixtureError::Zip(e.to_string()))?;
        let get = |name: &str| entries.iter().find(|(n, _)| n == name).map(|(_, d)| d);

        let manifest_bytes = get("manifest.json").ok_or(MtFixtureError::MissingManifest)?;
        let manifest: Manifest = serde_json::from_slice(manifest_bytes)
            .map_err(|e| MtFixtureError::MalformedManifest(e.to_string()))?;
        if manifest.schema_ver != SCHEMA_VER {
            return Err(MtFixtureError::UnsupportedSchemaVer {
                found: manifest.schema_ver,
            });
        }

        let features_bytes = get("features.json").ok_or(MtFixtureError::MissingFeatures)?;
        let features: Vec<FeatureSample> = serde_json::from_slice(features_bytes)
            .map_err(|e| MtFixtureError::MalformedFeatures(e.to_string()))?;

        let telemetry = match get("telemetry.json") {
            Some(bytes) => serde_json::from_slice(bytes)
                .map_err(|e| MtFixtureError::MalformedTelemetry(e.to_string()))?,
            None => Vec::new(),
        };

        let audio_wav = get("audio.wav").cloned();
        match (manifest.stream, &audio_wav) {
            (Stream::A, None) => return Err(MtFixtureError::StreamARequiresAudio),
            (Stream::B, Some(_)) => return Err(MtFixtureError::StreamBForbidsAudio),
            _ => {}
        }

        Ok(Bundle {
            manifest,
            features,
            telemetry,
            audio_wav,
        })
    }
}

/// The consent state machine behind the export dialog (spec/08 §8.6's
/// "Consent UX"):
/// - Stream B (feature-only) is the *default* — `include_audio` starts
///   `false`.
/// - Turning audio on requires, before export is allowed: a listen-through
///   of the exact exported clip, *then* an affirmative rights checkbox
///   (spec: "forces a listen-through... before export enables, plus an
///   affirmative... checkbox" — the ordering is deliberate, enforced by
///   [`ConsentState::rights_affirmable`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ConsentState {
    include_audio: bool,
    listened_through: bool,
    rights_affirmed: bool,
}

impl ConsentState {
    pub fn stream(&self) -> Stream {
        if self.include_audio {
            Stream::A
        } else {
            Stream::B
        }
    }

    pub fn include_audio(&self) -> bool {
        self.include_audio
    }

    pub fn listened_through(&self) -> bool {
        self.listened_through
    }

    pub fn rights_affirmed(&self) -> bool {
        self.rights_affirmed
    }

    /// Turning audio on/off doesn't itself clear `listened_through`/
    /// `rights_affirmed` — the UI only shows/enables those controls while
    /// `include_audio` is true, so a stale `true` sitting behind a hidden
    /// checkbox is inert. What *does* need to clear them is the exported
    /// clip itself changing underneath the dialog — see
    /// [`ConsentState::reset_for_new_clip`].
    pub fn set_include_audio(&mut self, include: bool) {
        self.include_audio = include;
    }

    /// Whether the rights checkbox may be checked yet — only after a
    /// listen-through, per spec's stated ordering.
    pub fn rights_affirmable(&self) -> bool {
        self.listened_through
    }

    /// Records that the exact clip was played (spec: "forces a
    /// listen-through of the exact clip"). Real playback is driven by the
    /// UI layer through the existing solo/seek/transport path (see
    /// `mictrace-desktop::contribute_dialog`'s doc comment for exactly what
    /// "played" means in this build); this is the pure state transition.
    pub fn mark_listened(&mut self) {
        self.listened_through = true;
    }

    /// Sets the rights affirmation — a no-op (stays `false`) if called
    /// before a listen-through, so a caller can wire a checkbox straight to
    /// this without separately gating its `clicked()` handler.
    pub fn set_rights_affirmed(&mut self, affirmed: bool) {
        self.rights_affirmed = affirmed && self.listened_through;
    }

    /// A fresh dialog open (or the export range changing under an already-
    /// open one) must not let a listen-through of a *different* clip
    /// silently satisfy this one's gate.
    pub fn reset_for_new_clip(&mut self) {
        self.listened_through = false;
        self.rights_affirmed = false;
    }

    /// Whether export may proceed right now: Stream B is always exportable;
    /// Stream A needs both consents.
    pub fn can_export(&self) -> bool {
        if !self.include_audio {
            true
        } else {
            self.listened_through && self.rights_affirmed
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::marked_events::FaultClass;

    fn sample(at: u64, fd_score: f32) -> FeatureSample {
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

    fn base_params(stream: Stream, audio_i16: Option<Vec<i16>>) -> BuildParams {
        BuildParams {
            stream,
            source: source_from_mark(),
            fault_class: Some(FaultClass::Moisture.slug().to_string()),
            mic: "DPA 4061".to_string(),
            sample_rate: 48_000,
            license: "CC0".to_string(),
            contributor: None,
            app_ver: "0.1.0".to_string(),
            features: vec![sample(0, 12.0), sample(48_000, 45.0)],
            telemetry: Vec::new(),
            regions: Vec::new(),
            audio_i16,
        }
    }

    // --- Consent state machine ------------------------------------------

    #[test]
    fn stream_b_is_the_default() {
        let consent = ConsentState::default();
        assert_eq!(consent.stream(), Stream::B);
        assert!(!consent.include_audio());
        assert!(
            consent.can_export(),
            "Stream B must be exportable with no extra consent steps"
        );
    }

    #[test]
    fn stream_a_requires_all_three_consents_in_order() {
        let mut consent = ConsentState::default();
        consent.set_include_audio(true);
        assert_eq!(consent.stream(), Stream::A);
        assert!(!consent.can_export(), "opting in alone must not be enough");

        // Rights can't be affirmed before a listen-through.
        consent.set_rights_affirmed(true);
        assert!(!consent.rights_affirmed());
        assert!(!consent.can_export());

        consent.mark_listened();
        assert!(consent.rights_affirmable());
        assert!(
            !consent.can_export(),
            "listen-through alone still isn't enough without the rights checkbox"
        );

        consent.set_rights_affirmed(true);
        assert!(consent.rights_affirmed());
        assert!(consent.can_export());
    }

    #[test]
    fn reset_for_new_clip_clears_a_stale_listen_and_affirmation() {
        let mut consent = ConsentState::default();
        consent.set_include_audio(true);
        consent.mark_listened();
        consent.set_rights_affirmed(true);
        assert!(consent.can_export());

        consent.reset_for_new_clip();
        assert!(!consent.listened_through());
        assert!(!consent.rights_affirmed());
        assert!(!consent.can_export());
    }

    // --- PII stripping ----------------------------------------------------

    #[test]
    fn sanitize_mic_keeps_only_the_mic_model() {
        let ctx = ChannelContext {
            channel_name: "Ch 12 — Jane Doe (lav)",
            actor_name: Some("Jane Doe"),
            note_text: Some("Jane sounded off tonight"),
            mic_model: Some("DPA 4061"),
        };
        assert_eq!(sanitize_mic(&ctx), "DPA 4061");
    }

    #[test]
    fn sanitize_mic_falls_back_when_unlinked() {
        let ctx = ChannelContext {
            channel_name: "Ch 3",
            actor_name: None,
            note_text: None,
            mic_model: None,
        };
        assert_eq!(sanitize_mic(&ctx), "unknown");
    }

    #[test]
    fn manifest_has_no_way_to_carry_pii_end_to_end() {
        // Build a bundle the way `contribute_dialog` would: only the
        // sanitized mic string ever reaches `BuildParams`, never the raw
        // channel/actor/note strings a caller had on hand.
        let ctx = ChannelContext {
            channel_name: "Ch 12 — Jane Doe (lav)",
            actor_name: Some("Jane Doe"),
            note_text: Some("Jane sounded off tonight"),
            mic_model: Some("DPA 4061"),
        };
        let mut params = base_params(Stream::B, None);
        params.mic = sanitize_mic(&ctx);
        let bundle = Bundle::build(params).unwrap();
        let bytes = bundle.to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("Jane"));
        assert!(!text.contains("Ch 12"));
    }

    // --- Stream A/B ↔ audio invariant -------------------------------------

    #[test]
    fn stream_b_bundle_contains_no_audio() {
        let bundle = Bundle::build(base_params(Stream::B, None)).unwrap();
        assert!(bundle.audio_wav.is_none());
        let bytes = bundle.to_bytes();
        let entries = crate::zip_store::unpack(&bytes).unwrap();
        assert!(!entries.iter().any(|(name, _)| name == "audio.wav"));
    }

    #[test]
    fn stream_a_bundle_embeds_playable_audio() {
        let samples: Vec<i16> = (0..1000).map(|i| (i % 500) as i16).collect();
        let bundle = Bundle::build(base_params(Stream::A, Some(samples.clone()))).unwrap();
        let audio = bundle.audio_wav.as_ref().unwrap();
        assert_eq!(&audio[0..4], b"RIFF");
        assert_eq!(audio.len(), 44 + samples.len() * 2);
    }

    #[test]
    fn build_rejects_stream_a_without_audio() {
        let err = Bundle::build(base_params(Stream::A, None)).unwrap_err();
        assert_eq!(err, MtFixtureError::StreamARequiresAudio);
        let err = Bundle::build(base_params(Stream::A, Some(Vec::new()))).unwrap_err();
        assert_eq!(err, MtFixtureError::StreamARequiresAudio);
    }

    #[test]
    fn build_rejects_stream_b_with_audio() {
        let err = Bundle::build(base_params(Stream::B, Some(vec![1, 2, 3]))).unwrap_err();
        assert_eq!(err, MtFixtureError::StreamBForbidsAudio);
    }

    // --- Round trip / import validation -----------------------------------

    #[test]
    fn stream_a_bundle_round_trips_through_bytes() {
        let samples: Vec<i16> = (0..2000).map(|i| (i % 300) as i16).collect();
        let bundle = Bundle::build(base_params(Stream::A, Some(samples))).unwrap();
        let bytes = bundle.to_bytes();
        let restored = Bundle::from_bytes(&bytes).unwrap();
        assert_eq!(restored, bundle);
    }

    #[test]
    fn stream_b_bundle_round_trips_through_bytes() {
        let bundle = Bundle::build(base_params(Stream::B, None)).unwrap();
        let bytes = bundle.to_bytes();
        let restored = Bundle::from_bytes(&bytes).unwrap();
        assert_eq!(restored, bundle);
    }

    #[test]
    fn bundle_with_telemetry_round_trips() {
        let mut params = base_params(Stream::B, None);
        params.telemetry = vec![TelemetryEntry {
            t_s: 0.0,
            rf_a_dbm: Some(-45),
            rf_b_dbm: Some(-50),
            quality: Some(4),
            battery: Some(80),
            carrier: true,
        }];
        let bundle = Bundle::build(params).unwrap();
        let bytes = bundle.to_bytes();
        let restored = Bundle::from_bytes(&bytes).unwrap();
        assert_eq!(restored.telemetry, bundle.telemetry);
    }

    #[test]
    fn from_bytes_rejects_a_bundle_missing_manifest() {
        let bytes = crate::zip_store::pack(&[("features.json", b"[]")]);
        let err = Bundle::from_bytes(&bytes).unwrap_err();
        assert_eq!(err, MtFixtureError::MissingManifest);
    }

    #[test]
    fn from_bytes_rejects_a_bundle_missing_features() {
        let manifest = serde_json::to_vec(&Manifest {
            schema_ver: SCHEMA_VER,
            app_ver: "0.1.0".into(),
            stream: Stream::B,
            source: Source::Mark,
            fault_class: None,
            mic: "unknown".into(),
            sample_rate: 48_000,
            license: "CC0".into(),
            contributor: None,
            regions: Vec::new(),
        })
        .unwrap();
        let bytes = crate::zip_store::pack(&[("manifest.json", &manifest)]);
        let err = Bundle::from_bytes(&bytes).unwrap_err();
        assert_eq!(err, MtFixtureError::MissingFeatures);
    }

    #[test]
    fn from_bytes_rejects_a_stream_a_manifest_with_no_audio() {
        let manifest = serde_json::to_vec(&Manifest {
            schema_ver: SCHEMA_VER,
            app_ver: "0.1.0".into(),
            stream: Stream::A,
            source: Source::Mark,
            fault_class: None,
            mic: "unknown".into(),
            sample_rate: 48_000,
            license: "CC0".into(),
            contributor: None,
            regions: Vec::new(),
        })
        .unwrap();
        let bytes =
            crate::zip_store::pack(&[("manifest.json", &manifest), ("features.json", b"[]")]);
        let err = Bundle::from_bytes(&bytes).unwrap_err();
        assert_eq!(err, MtFixtureError::StreamARequiresAudio);
    }

    #[test]
    fn from_bytes_rejects_unsupported_schema_ver() {
        let bytes = crate::zip_store::pack(&[(
            "manifest.json",
            br#"{"schema_ver":99,"app_ver":"x","stream":"B","source":{"kind":"mark"},
                "fault_class":null,"mic":"x","sample_rate":48000,"license":"CC0","contributor":null}"#,
        ), ("features.json", b"[]")]);
        let err = Bundle::from_bytes(&bytes).unwrap_err();
        assert_eq!(err, MtFixtureError::UnsupportedSchemaVer { found: 99 });
    }

    #[test]
    fn from_bytes_rejects_malformed_manifest_json() {
        let bytes =
            crate::zip_store::pack(&[("manifest.json", b"{ not json"), ("features.json", b"[]")]);
        assert!(matches!(
            Bundle::from_bytes(&bytes).unwrap_err(),
            MtFixtureError::MalformedManifest(_)
        ));
    }

    #[test]
    fn source_from_alert_never_carries_the_by_operator_name() {
        let status = AlertStatus::Acked {
            by: "Jane Doe".to_string(),
        };
        let source = source_from_alert(AlertKind::Fd, &status);
        let json = serde_json::to_string(&source).unwrap();
        assert!(!json.contains("Jane"));
        assert_eq!(
            source,
            Source::Alert {
                alert_kind: "Fd".to_string(),
                verdict: "acked".to_string()
            }
        );
    }
}
