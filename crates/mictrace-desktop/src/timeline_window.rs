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
//!   `lf_thump`, `click_low`, `rattle`, `env_ceiling`) sampled as neutral
//!   placeholders (`0.0`/`false`) through M3.15 — a live 1 Hz score series
//!   existed, but [`feature_samples_from_pcm`] builds its slice from an
//!   arbitrary drag-selected range of *raw replay PCM*, which doesn't line
//!   up with the decimator's absolute 1-second point boundaries unless the
//!   range happens to start exactly on one. That cut is **closed** (X.56):
//!   rather than joining the misaligned live series, `fd_aggregates_from_pcm`
//!   re-runs the real detector over the exported buffer itself, which is
//!   both alignment-free and reproducible by whoever receives the bundle.
//!   `mute_stuck` is the one field still structurally unfirable here (it
//!   needs a telemetry carrier join) — see that function's doc comment.
//!   `rms_db`/`peak_db` (spec/02 §2.7's decimator-owned level series) stay
//!   computed straight from the replay ring's own samples with the identical
//!   RMS/peak math `mictrace_engine::decimate::ChannelDecimator` uses.
//! - The Timeline window's header (spec/05 §5.3: actor photo, role, mic-asset
//!   chip, notebook note) needs `ActorProfile`/`Notebook` entities that still
//!   don't exist in this codebase (M5.11) — the window keeps M1/M2's plain
//!   channel-name heading for the actor/role/note pieces. The mic-asset chip
//!   itself now lands (M5.8, `crate::mic_asset_view`) since `MicAsset`
//!   landed in M5.7 — see that module's own doc comment for the chip/history
//!   view and why it's server-mode only.
//! - No [Contribute…] anywhere in this window — not on a marker pin, not on
//!   the drag-select toolbar (spec/05 §5.3, spec/08 §8.6). Contribution is an
//!   alerts-panel action; a fault FD never fired on is marked here first and
//!   contributed from that mark's row over there.

use std::ops::Range;

use mictrace_core::alerts::{AlertEvent, AlertKind, AlertStatus, LikelyCause};
use mictrace_core::marked_events::{FaultClass, FeatureSample};
use mictrace_engine::fd::{FdChannel, FdFeatures, FdFusion, FdScore};
use mictrace_engine::fixture_gate::DEFAULT_BLOCK_LEN;
use mictrace_engine::meters::ChannelMeter;
use mictrace_engine::replay::i16_to_f32;

use crate::alerts_panel;
use crate::mic_asset_view::MicLinkForm;
use crate::viewmodel::{amplitude_to_db, behind_label};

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
/// FD-derived fields are re-detected from `pcm` itself by
/// [`fd_aggregates_from_pcm`] — see that function for the pipeline and the
/// one field (`mute_stuck`) that structurally cannot fire here.
pub fn feature_samples_from_pcm(
    pcm: &[i16],
    range_start: u64,
    sample_rate: u32,
) -> Vec<FeatureSample> {
    let samples_per_point = usize::try_from(sample_rate).unwrap_or(1).max(1);
    let fd = fd_aggregates_from_pcm(pcm, sample_rate, samples_per_point);
    let mut out = Vec::with_capacity(pcm.len() / samples_per_point + 1);
    let mut chunk_start = range_start;
    for (i, chunk) in pcm.chunks(samples_per_point).enumerate() {
        let mut sum_sq = 0.0f64;
        let mut peak = 0.0f32;
        for &raw in chunk {
            let s = i16_to_f32(raw);
            sum_sq += f64::from(s) * f64::from(s);
            peak = peak.max(s.abs());
        }
        let rms = (sum_sq / chunk.len().max(1) as f64).sqrt() as f32;
        let fd = fd.get(i).copied().unwrap_or_default();
        out.push(FeatureSample {
            at: chunk_start,
            rms_db: amplitude_to_db(rms),
            peak_db: amplitude_to_db(peak),
            fd_score: fd.fd_score,
            moisture: fd.moisture,
            click_rate: fd.click_rate,
            hf_ratio: fd.hf_ratio,
            dropout: fd.dropout,
            dc_offset: fd.dc_offset,
            mute_stuck: fd.mute_stuck,
            lf_thump: fd.lf_thump,
            click_low: fd.click_low,
            rattle: fd.rattle,
            env_ceiling: fd.env_ceiling,
        });
        chunk_start += chunk.len() as u64;
    }
    out
}

/// One 1-second point's worth of FD output, reduced from the per-block
/// [`FdFeatures`]/[`FdScore`] pairs whose blocks started inside that second.
#[derive(Debug, Clone, Copy, Default)]
struct FdAggregate {
    fd_score: f32,
    moisture: bool,
    click_rate: f32,
    hf_ratio: f32,
    dropout: bool,
    dc_offset: f32,
    mute_stuck: bool,
    lf_thump: f32,
    click_low: f32,
    rattle: f32,
    env_ceiling: bool,
    /// `hf_ratio`'s sample-weighted running sum and weight — see [`Self::fold`]
    /// for why that one feature averages instead of taking a max. Resolved
    /// into `hf_ratio` by [`Self::finish`].
    hf_sum: f64,
    hf_weight: f64,
}

impl FdAggregate {
    /// Folds one block's detector output in.
    ///
    /// **Event-shaped features take the max over the second** — `fd_score`,
    /// `click_rate`, `click_low`, `rattle`, `lf_thump` — and booleans take
    /// "any block in this second". That's the same reduction
    /// `mictrace_engine::decimate::ChannelDecimator` already applies to
    /// `fd_score` when it builds a timeline point (`point_fd_max`), so a
    /// `features.json` point and the FD lane's point for the same second
    /// agree instead of disagreeing by choice of reducer. A crackle is an
    /// event *inside* the second, and averaging it against the ~199 quiet
    /// blocks around it would bury exactly what the corpus is being handed
    /// the clip for.
    ///
    /// Two features are reduced differently, because a max would misreport
    /// what they mean:
    /// - **`dc_offset` keeps the largest magnitude, sign intact.** It's
    ///   signed (spec/02 §2.5's "slow-averaged block mean, signed"), so a
    ///   plain max reports `0.0` for a channel sitting at a steady
    ///   *negative* offset — dropping the whole fault.
    /// - **`hf_ratio` takes a sample-weighted mean.** It's a proportion, not
    ///   an event, and the detector that consumes it
    ///   (`fd::MoistureDetector`) reduces it the same way — a time-weighted
    ///   bucket mean. A max would also invert the feature's own meaning:
    ///   moisture is `hf_ratio` *falling*, which the maximum over a second
    ///   structurally cannot show.
    ///
    ///   A mean is only safe here because `FdFeatures::hf_ratio` is now
    ///   range-guaranteed at the source (X.57). It wasn't: the first
    ///   near-silent block after a loud one used to divide the split
    ///   filter's ringing state by an all-but-zero denominator and emit
    ///   values like `3.4e9`, and one such block swamps any mean. This
    ///   deliberately does *not* re-clamp — a second enforcement point here
    ///   would quietly mask a regression in that guarantee, which
    ///   `hf_ratio_stays_inside_its_documented_range_across_a_signal_to_silence_edge`
    ///   exists to catch.
    fn fold(&mut self, features: &FdFeatures, score: &FdScore, block_len: usize) {
        self.fd_score = self.fd_score.max(score.score);
        self.moisture |= score.moisture;
        self.click_rate = self.click_rate.max(features.click_rate);
        self.hf_sum += f64::from(features.hf_ratio) * block_len as f64;
        self.hf_weight += block_len as f64;
        self.dropout |= features.dropout;
        if features.dc_offset.abs() > self.dc_offset.abs() {
            self.dc_offset = features.dc_offset;
        }
        self.mute_stuck |= features.mute_stuck;
        self.lf_thump = self.lf_thump.max(features.lf_thump);
        self.click_low = self.click_low.max(features.click_low);
        self.rattle = self.rattle.max(features.rattle);
        self.env_ceiling |= features.env_ceiling;
    }

    /// Resolves the running `hf_ratio` mean once the second's blocks are all
    /// folded in. A second nothing landed in (only reachable if a block
    /// length ever exceeded a point) keeps `0.0`.
    fn finish(&mut self) {
        if self.hf_weight > 0.0 {
            self.hf_ratio = (self.hf_sum / self.hf_weight) as f32;
        }
    }
}

/// Re-runs fault detection over `pcm` offline and reduces it to one
/// [`FdAggregate`] per `samples_per_point`-sized second.
///
/// This is the same three-stage pipeline the live tick loop runs
/// (`ChannelMeter` → [`FdChannel::process_block`] → [`FdFusion::process`],
/// see `mictrace_server::engine_thread`) at the same
/// [`DEFAULT_BLOCK_LEN`] block size production uses, and the same one
/// `mictrace_engine::calibrate::detector_for` drives offline over corpus
/// WAVs — so a contributed bundle's `features.json` is scored by the
/// detector that would have seen the audio live, not by a second
/// approximation of it.
///
/// **Why re-detect instead of joining the live series**: the live 1 Hz
/// series (TODO M3.15) is indexed on the decimator's own absolute
/// second boundaries, and `pcm` here is an arbitrary drag-selected /
/// alert-widened range that only lands on one of those boundaries by
/// accident. Re-running the detector over the exported buffer sidesteps
/// that alignment problem entirely — the features are computed from the
/// very samples the bundle ships, which is also the property that makes
/// them reproducible by anyone who receives the bundle.
///
/// Blocks run continuously across the whole buffer (only the final one is
/// short) rather than restarting at each second, matching live block
/// boundaries; each block folds into the second its *first* sample falls
/// in.
///
/// Two honest limits, both consequences of this being an offline pass over
/// a finite buffer rather than a live channel:
/// - **`mute_stuck` never fires.** It's defined as "RMS at/below the noise
///   floor *while telemetry reports a carrier*" (spec/02 §2.5), and no
///   telemetry is joined here — `carrier_present` is `None`, the same
///   choice `calibrate::detector_for` makes. A `false` in the exported
///   series therefore means "not evaluated", not "evaluated and clear".
///   Joining the bundle's own `telemetry.json` carrier track is a separate
///   piece of work (its readings are wall-clock stamped and need the same
///   approximate rebasing `telemetry_series_for_clip` documents).
/// - **The detector starts cold.** `FdChannel`'s envelope/noise-floor/
///   loud-reference EWMAs and `FdFusion`'s attack/release hysteresis all
///   seed from the first block, so the opening moments of a clip read
///   slightly differently than they did live with minutes of history
///   behind them. spec/08 §8.9's 5 s of clean lead-in exists partly for
///   this: on an export that has it, the warm-up lands in lead-in rather
///   than on the fault.
fn fd_aggregates_from_pcm(
    pcm: &[i16],
    sample_rate: u32,
    samples_per_point: usize,
) -> Vec<FdAggregate> {
    if pcm.is_empty() || sample_rate == 0 {
        return Vec::new();
    }
    let mut meter = ChannelMeter::new(0, sample_rate);
    let mut channel = FdChannel::new(0, sample_rate);
    let mut fusion = FdFusion::new(0);
    let block_len = DEFAULT_BLOCK_LEN.min(pcm.len()).max(1);

    let mut out = vec![FdAggregate::default(); pcm.len().div_ceil(samples_per_point)];
    let mut block = Vec::with_capacity(block_len);
    for (index, raw) in pcm.chunks(block_len).enumerate() {
        block.clear();
        block.extend(raw.iter().copied().map(i16_to_f32));
        let rms_db = meter.process_block(&block).rms_db;
        let features = channel.process_block(&block, None);
        let dt_s = block.len() as f32 / sample_rate as f32;
        let score = fusion.process(&features, rms_db, dt_s);
        let point = index * block_len / samples_per_point;
        if let Some(agg) = out.get_mut(point) {
            agg.fold(&features, &score, block.len());
        }
    }
    for agg in &mut out {
        agg.finish();
    }
    out
}

/// What a [`TimelineMarker`] stands for — drives its colour, its glyph
/// (alerts hang from the lane's top edge, marks rise from the bottom) and
/// its hover text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MarkerSource {
    /// An `AlertEvent`. `cleared` events (the condition has since resolved)
    /// stay on the timeline — a tech scrubbing back to see "what happened"
    /// needs the glitch that already went away at least as much as the one
    /// still active — and are drawn dimmer.
    Alert {
        kind: AlertKind,
        cause: LikelyCause,
        cleared: bool,
    },
    /// A "Mark as fault" `MarkedEvent`.
    Fault { class: Option<FaultClass> },
}

/// One event pin on the Timeline window's level lane (spec/05 §5.3). `at` is
/// where the event *happened* — what the pin is drawn at, so it sits on the
/// disturbance in the waveform — while `seek` is where clicking it jumps the
/// replay cursor: an alert's auto-linked `replay_range.start` (10 s of
/// lead-in, the same instant the alerts panel's ▶ replays from), a mark's
/// range start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimelineMarker {
    pub at: u64,
    pub seek: u64,
    pub source: MarkerSource,
}

impl TimelineMarker {
    pub fn alert(event: &AlertEvent) -> Self {
        Self {
            at: event.at,
            seek: event.replay_range.start,
            source: MarkerSource::Alert {
                kind: event.kind,
                cause: event.likely_cause,
                cleared: matches!(event.status, AlertStatus::Cleared),
            },
        }
    }

    pub fn fault(range_start: u64, class: Option<FaultClass>) -> Self {
        Self {
            at: range_start,
            seek: range_start,
            source: MarkerSource::Fault { class },
        }
    }

    /// Hover text: what happened and how long ago, in the same `-MM:SS.T`
    /// convention as the transport strip and the crosshair readout.
    pub fn tooltip(&self, live_edge: u64, sample_rate: u32) -> String {
        let when = behind_label(live_edge.saturating_sub(self.at), sample_rate);
        let what = match self.source {
            MarkerSource::Alert {
                kind,
                cause,
                cleared,
            } => {
                let mut text = format!("{} alert", alerts_panel::kind_label(kind));
                if cleared {
                    text.push_str(" (cleared)");
                }
                // An unclassified FD alert has nothing to add; every other
                // kind names its own cause (`alerts_panel::cause_label`).
                if !(kind == AlertKind::Fd && cause == LikelyCause::Unknown) {
                    text.push_str(&format!(
                        " — cause: {}",
                        alerts_panel::cause_label(kind, cause)
                    ));
                }
                text
            }
            MarkerSource::Fault { class } => {
                format!("Marked fault — {}", fault_class_label(class))
            }
        };
        format!("{what}\n{when} · click to jump here")
    }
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

    // --- FD re-detection over the exported buffer (X.56) -----------------
    //
    // 48 kHz throughout: every FD constant is tuned in Hz against a real
    // rate (spec/02 §2.5's band splits, the click envelope's 0.5 s tau),
    // so unlike the RMS/peak tests above these can't use a tiny readable
    // "sample rate" without testing a detector nobody ships.

    const SR: u32 = 48_000;

    /// `secs` seconds of `value`, as raw i16 replay samples.
    fn steady(value: f32, secs: usize) -> Vec<i16> {
        samples(&vec![value; secs * SR as usize])
    }

    #[test]
    fn silence_re_detects_as_no_fault_at_all() {
        let out = feature_samples_from_pcm(&steady(0.0, 2), 0, SR);
        assert_eq!(out.len(), 2);
        for point in &out {
            assert_eq!(point.fd_score, 0.0, "silence must not score");
            assert_eq!(point.click_rate, 0.0);
            assert_eq!(point.click_low, 0.0);
            assert_eq!(point.rattle, 0.0);
            assert!(!point.moisture);
            assert!(!point.dropout);
            assert!(!point.env_ceiling);
        }
    }

    #[test]
    fn a_click_burst_lands_in_the_second_it_actually_happened() {
        // Quiet-but-not-silent background across 3 s, with full-scale
        // impulses only in the middle second. This is the property the
        // whole per-second attribution exists for: a corpus consumer reads
        // `at` to know *when*, so a click in second 1 must not smear into
        // seconds 0 and 2.
        let mut pcm = vec![0.01f32; 3 * SR as usize];
        for i in 0..20 {
            pcm[SR as usize + i * 2_000] = 0.9;
        }
        let out = feature_samples_from_pcm(&samples(&pcm), 0, SR);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].click_rate, 0.0, "no clicks before the burst");
        assert!(
            out[1].click_rate > 0.0,
            "the burst second must report clicks, got {}",
            out[1].click_rate
        );
        assert_eq!(out[2].click_rate, 0.0, "no clicks after the burst");
        assert!(
            out[1].fd_score > out[0].fd_score,
            "the fused score must rise on the burst second: {} vs {}",
            out[1].fd_score,
            out[0].fd_score
        );
    }

    #[test]
    fn dc_offset_keeps_its_sign_rather_than_maxing_to_zero() {
        // A steady negative bias: the aggregate keeps the largest
        // *magnitude* seen, so a plain `max` reducer would report 0.0 here
        // and silently drop the whole fault.
        let out = feature_samples_from_pcm(&steady(-0.25, 2), 0, SR);
        assert!(
            out[1].dc_offset < 0.0,
            "a negative bias must survive the reducer, got {}",
            out[1].dc_offset
        );
    }

    #[test]
    fn hf_ratio_separates_a_bright_signal_from_a_dark_one() {
        // Nyquist-rate alternation is all HF; a 100 Hz sine is all LF.
        let bright: Vec<f32> = (0..2 * SR as usize)
            .map(|i| if i % 2 == 0 { 0.3 } else { -0.3 })
            .collect();
        let dark: Vec<f32> = (0..2 * SR as usize)
            .map(|i| (i as f32 * 100.0 * std::f32::consts::TAU / SR as f32).sin() * 0.3)
            .collect();
        let bright = feature_samples_from_pcm(&samples(&bright), 0, SR);
        let dark = feature_samples_from_pcm(&samples(&dark), 0, SR);
        assert!(
            bright[1].hf_ratio > dark[1].hf_ratio,
            "bright {} should out-read dark {}",
            bright[1].hf_ratio,
            dark[1].hf_ratio
        );
    }

    #[test]
    fn hf_ratio_stays_inside_its_documented_range_across_a_signal_to_silence_edge() {
        // The regression this pins: `FdChannel` divides its still-ringing
        // HF filter state by an all-but-zero total energy on the first
        // digitally-silent block after a loud one, emitting values in the
        // billions (see `FdAggregate::fold`). Without the per-block clamp
        // one such block swamps the whole second's mean, and the exported
        // series carries a number no consumer can interpret.
        let mut pcm: Vec<f32> = (0..SR as usize)
            .map(|i| (i as f32 * 1_000.0 * std::f32::consts::TAU / SR as f32).sin() * 0.5)
            .collect();
        pcm.extend(std::iter::repeat_n(0.0, SR as usize));
        let out = feature_samples_from_pcm(&samples(&pcm), 0, SR);
        for point in &out {
            assert!(
                (0.0..=1.0).contains(&point.hf_ratio),
                "hf_ratio {} escaped 0.0..=1.0",
                point.hf_ratio
            );
        }
    }

    #[test]
    fn mute_stuck_stays_false_because_no_telemetry_is_joined() {
        // Not a placeholder: `mute_stuck` is defined jointly over audio and
        // a telemetry carrier (spec/02 §2.5), and this offline pass has no
        // carrier track to join — so `false` here means "not evaluated".
        // Pinned so that joining telemetry later has to come back and
        // rewrite this test deliberately.
        let out = feature_samples_from_pcm(&steady(0.0, 2), 0, SR);
        assert!(out.iter().all(|p| !p.mute_stuck));
    }

    #[test]
    fn fd_aggregates_cover_every_point_including_a_partial_trailing_second() {
        let pcm = steady(0.1, 1);
        let half = &pcm[..pcm.len() / 2];
        let out = feature_samples_from_pcm(half, 0, SR);
        assert_eq!(out.len(), 1, "a half-second still yields its own point");
    }

    #[test]
    fn fd_aggregates_are_empty_for_an_unusable_buffer() {
        assert!(fd_aggregates_from_pcm(&[], SR, SR as usize).is_empty());
        assert!(fd_aggregates_from_pcm(&[0; 16], 0, 1).is_empty());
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

    fn alert_event(status: AlertStatus, cause: LikelyCause) -> AlertEvent {
        AlertEvent {
            id: 0,
            kind: AlertKind::Fd,
            channel: 3,
            at: 1_000,
            value: 80.0,
            replay_range: 400..1_700,
            likely_cause: cause,
            status,
        }
    }

    #[test]
    fn alert_marker_sits_at_the_event_but_seeks_to_the_lead_in() {
        let m = TimelineMarker::alert(&alert_event(AlertStatus::Active, LikelyCause::Unknown));
        assert_eq!((m.at, m.seek), (1_000, 400));
    }

    #[test]
    fn cleared_alerts_keep_a_marker_flagged_cleared() {
        let m = TimelineMarker::alert(&alert_event(AlertStatus::Cleared, LikelyCause::Unknown));
        assert!(matches!(
            m.source,
            MarkerSource::Alert { cleared: true, .. }
        ));
        let m = TimelineMarker::alert(&alert_event(AlertStatus::Active, LikelyCause::Unknown));
        assert!(matches!(
            m.source,
            MarkerSource::Alert { cleared: false, .. }
        ));
    }

    #[test]
    fn fault_marker_seeks_to_where_it_sits() {
        let m = TimelineMarker::fault(500, None);
        assert_eq!((m.at, m.seek), (500, 500));
    }

    #[test]
    fn tooltip_names_kind_age_and_known_cause() {
        let m = TimelineMarker::alert(&alert_event(AlertStatus::Cleared, LikelyCause::RfLink));
        let t = m.tooltip(1_000 + 48_000 * 90, 48_000);
        assert!(t.contains("FD alert (cleared) — cause: RF link"), "{t}");
        assert!(t.contains("-01:30.0"), "{t}");
        let f = TimelineMarker::fault(0, Some(FaultClass::CableStrain)).tooltip(0, 48_000);
        assert!(f.contains("Marked fault — Cable strain"), "{f}");
    }

    #[test]
    fn unknown_cause_is_left_out_of_the_tooltip() {
        let m = TimelineMarker::alert(&alert_event(AlertStatus::Active, LikelyCause::Unknown));
        assert!(!m.tooltip(1_000, 48_000).contains("cause"));
    }

    #[test]
    fn non_fd_alerts_name_their_own_cause_in_the_tooltip() {
        let mut event = alert_event(AlertStatus::Active, LikelyCause::Unknown);
        event.kind = AlertKind::Peak;
        let t = TimelineMarker::alert(&event).tooltip(1_000, 48_000);
        assert!(t.contains("cause: Input level"), "{t}");
        assert!(!t.contains("Unknown"), "{t}");
    }
}
