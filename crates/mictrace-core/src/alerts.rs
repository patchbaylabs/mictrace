//! Core alert engine (spec/04-data-model.md §4.3): threshold evaluation with
//! hysteresis, per-channel/per-group threshold overrides, the auto-linked
//! replay range, and the `Active -> Acked|Dismissed -> Cleared` lifecycle.
//!
//! Runs host-side (spec calls it "the alert engine on T3"), not in
//! `mictrace-engine`'s per-tick hot path: it's fed already-computed
//! [`MeterFrame`]s and FD scores once per evaluation cadence (the host
//! decides that cadence — nothing here assumes a fixed tick rate beyond the
//! `dt_s` each [`ChannelReading`] carries), and does ordinary allocation
//! (`Vec`/`HashMap`) freely; the `mictrace-engine` no-alloc/no-unwrap rules
//! are specific to the audio callback path and don't apply to this crate.
//!
//! `Battery`/`LowRf` (TODO M5.5, spec/04 §4.3) are evaluated the same way,
//! fed from a [`TelemetryReading`] (spec/04 §4.5's `TelemetrySample`,
//! resolved to a channel by the server's telemetry poller) alongside each
//! [`ChannelReading`] — see [`AlertEngine::evaluate`]'s Battery/LowRf blocks
//! for the exact rules and the spec lines they cite. Unbound channels simply
//! never get a `ChannelReading::telemetry` reading at all (spec/04 §4.5:
//! "Unbound channels simply have no RF/battery/quality series or alerts"),
//! so they never evaluate these two kinds — no separate "is this channel
//! bound" check needed here.
//!
//! Scope cuts (spec is normative):
//! - `likely_cause` RF-correlation fusion (TODO M5.6, spec/08 §8.3) is
//!   implemented below (see [`AlertEngine::evaluate`]'s Fd-firing branch and
//!   [`classify_window`]) — only [`AlertKind::Fd`] events are ever
//!   classified away from `Unknown`. `Battery`/`LowRf` events always carry
//!   `Unknown`: fusion classifies *other* kinds' events by correlating them
//!   with RF, it doesn't classify RF events themselves (they describe the RF
//!   link directly). `Peak`/`Silence` also always stay `Unknown` — spec/08
//!   §8.3's rule fires "when an FD event (dropout, click burst, pumping)
//!   fires", and `AlertKind::Fd` (formerly `Scp`) is exactly that: the fused
//!   Tier-1 score (spec/02 §2.5) that rolls every audio-domain fault feature
//!   (dropout, click burst, pumping, `mute_stuck`, ...) into one alert kind.
//!   Peak/Silence are level-domain conditions, not FD events.
//! - Per-group overrides are keyed by [`GroupId`] (now `crate::groups::
//!   Group`'s real id, M5.9 — see that re-export's own doc comment).
//!   `AlertConfig`'s resolution order (channel override, then group
//!   override, then global) is spec-correct; the host resolves each
//!   channel's live `group` via `crate::groups::group_for_channel` before
//!   calling [`AlertConfig::thresholds_for`] (`mictrace-desktop`'s
//!   `evaluate_alerts`).
//! - `Acked`/`Dismissed`'s `by` field is a plain `String` (a display name)
//!   rather than spec's `ClientName` — that type doesn't exist anywhere in
//!   the codebase yet (it's introduced with M4's network/proto layer).

use std::collections::HashMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use mictrace_engine::meters::MeterFrame;

pub use crate::patch::ChannelId;

/// Key for per-group threshold overrides (spec/04 §4.3's `AlertConfig`).
/// Previously a placeholder `u32` alias defined right here (this module's
/// doc comment used to read "the real `Group` entity lands in M5.9") — the
/// real `crate::groups::Group` entity now exists (M5.9), so this just
/// re-exports its id type, the same "placeholder promoted to the real
/// thing" move `crate::mic_inventory::MicAssetId` made for
/// `crate::marked_events` at M5.7. Callers that don't group a channel can
/// still simply always pass `None` to [`AlertConfig::thresholds_for`].
pub use crate::groups::GroupId;

/// Samples since engine start — the same clock `mictrace_engine::replay`
/// uses (spec/02 §2.3).
pub type SampleTime = u64;

/// spec/04 §4.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlertKind {
    Peak,
    /// (formerly `Scp`)
    #[serde(alias = "Scp")]
    Fd,
    Silence,
    Battery,
    LowRf,
}

/// spec/04 §4.3. Field-for-field match, including the documented defaults.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AlertThresholds {
    pub peak_dbfs: f32,
    /// (formerly `scp_score`)
    #[serde(alias = "scp_score")]
    pub fd_score: u8,
    pub silence_dbfs: f32,
    pub silence_hold_s: u16,
    pub battery_min: u8,
    pub rf_min_dbm: i16,
}

impl Default for AlertThresholds {
    fn default() -> Self {
        Self {
            peak_dbfs: -1.0,
            fd_score: 60,
            silence_dbfs: -60.0,
            silence_hold_s: 10,
            battery_min: 20,
            rf_min_dbm: -85,
        }
    }
}

/// spec/04 §4.3 / spec/08 §8.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LikelyCause {
    #[default]
    Unknown,
    RfLink,
    Hardware,
}

/// spec/04 §4.3's lifecycle: `Active -> Acked { by } | Dismissed { by } ->
/// Cleared`. Ack/Dismiss are only legal from `Active` (see
/// [`AlertEngine::ack`]/[`AlertEngine::dismiss`]); `Cleared` is reached
/// automatically, from *any* prior state, once the underlying condition
/// resolves (hysteresis-confirmed) — a tech doesn't have to touch an alert
/// for it to stop being true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AlertStatus {
    Active,
    Acked { by: String },
    Dismissed { by: String },
    Cleared,
}

/// spec/04 §4.3: "An `AlertEvent` carries kind, channel, sample-time, peak
/// value, and auto-links the matching replay range."
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertEvent {
    pub id: u64,
    pub kind: AlertKind,
    pub channel: ChannelId,
    /// Sample-time the alert first fired (post-hysteresis).
    pub at: SampleTime,
    /// Spec's "peak value" — the metric that crossed the threshold: peak
    /// dBFS for `Peak`, RMS dBFS for `Silence`, the 0..=100 FD score for
    /// `Fd`.
    pub value: f32,
    /// `at - 10s .. at + 5s` (spec/04 §4.3), in samples.
    pub replay_range: Range<SampleTime>,
    pub likely_cause: LikelyCause,
    pub status: AlertStatus,
}

/// spec/04 §4.3: `AlertConfig` — "global thresholds + per-group/channel
/// overrides".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AlertConfig {
    pub global: AlertThresholds,
    pub group_overrides: HashMap<GroupId, AlertThresholds>,
    pub channel_overrides: HashMap<ChannelId, AlertThresholds>,
}

impl AlertConfig {
    pub fn new(global: AlertThresholds) -> Self {
        Self {
            global,
            group_overrides: HashMap::new(),
            channel_overrides: HashMap::new(),
        }
    }

    /// Resolution order per spec/04 §4.1's `alert_overrides: AlertThresholds?
    /// (else group/global)`: a channel-level override wins, then a
    /// group-level override (if `group` is `Some` and bound), else `global`.
    pub fn thresholds_for(&self, channel: ChannelId, group: Option<GroupId>) -> AlertThresholds {
        if let Some(t) = self.channel_overrides.get(&channel) {
            return *t;
        }
        if let Some(g) = group {
            if let Some(t) = self.group_overrides.get(&g) {
                return *t;
            }
        }
        self.global
    }
}

/// Errors from [`AlertEngine::ack`]/[`AlertEngine::dismiss`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AlertError {
    #[error("no alert with id {0}")]
    NotFound(u64),
    #[error("alert {0} is not Active (already acked, dismissed, or cleared)")]
    NotActive(u64),
}

/// One channel's freshly resolved receiver telemetry for this evaluation
/// call — the subset of spec/04 §4.5's `TelemetrySample` that Battery/LowRf
/// evaluation needs (`quality`/`source_id`/`rx_channel` aren't consulted by
/// any `AlertThresholds` field, so they stay out of this type; a caller
/// already has the full `TelemetryUpdate` for anything else it needs). A
/// per-field `None` means "this receiver protocol/reading doesn't report
/// that metric this tick", not "channel unbound" — an unbound channel
/// instead passes `ChannelReading::telemetry = None` entirely (spec/04
/// §4.5's "Unbound channels simply have no RF/battery/quality series or
/// alerts").
#[derive(Debug, Clone, Copy)]
pub struct TelemetryReading {
    /// Percent, 0-100, normalized across protocols (spec/04 §4.5).
    pub battery: Option<u8>,
    /// RF antenna A signal strength, dBm (spec/04 §4.5).
    pub rf_a_dbm: Option<i16>,
    /// RF antenna B signal strength, dBm (spec/04 §4.5).
    pub rf_b_dbm: Option<i16>,
    /// Whether the receiver currently sees a carrier at all (spec/04 §4.5)
    /// — unlike the two fields above this is never `Option`; every
    /// `TelemetrySample`/`TelemetryUpdate` carries a real `bool` here.
    pub carrier: bool,
    /// Audio/RF quality, normalized 0-5 across protocols (spec/04 §4.5). Not
    /// consulted by `AlertThresholds` (no spec'd numeric field for it, see
    /// this struct's original doc note above), but RF-correlation fusion
    /// (spec/08 §8.3: "either antenna below `rf_min_dbm` or quality drop")
    /// reads it via [`classify_window`] — the one caller of this field.
    pub quality: Option<u8>,
}

/// One evaluation cycle's input for one channel: whatever the host has
/// freshly computed this call (a live `MeterFrame`, an FD score, resolved
/// telemetry, or any subset of the three — each may be `None` if that
/// signal isn't available for this channel, e.g. no FD fusion running yet
/// (M3.6's own scope cut) or no receiver bound to this channel (spec/04
/// §4.5)).
#[derive(Debug, Clone, Copy)]
pub struct ChannelReading {
    pub channel: ChannelId,
    pub group: Option<GroupId>,
    /// Sample-time this reading represents.
    pub at: SampleTime,
    /// Elapsed seconds since the previous reading for this channel — drives
    /// the hysteresis dwell timers. The host's evaluation cadence need not
    /// be fixed; this is measured, not assumed.
    pub dt_s: f32,
    pub meter: Option<MeterFrame>,
    /// FD fused score, `0.0..=100.0` (`mictrace_engine::fd::FdScore::score`).
    pub fd_score: Option<f32>,
    /// This channel's resolved receiver telemetry this tick, if any is
    /// bound (spec/04 §4.5) — drives `AlertKind::Battery`/`AlertKind::LowRf`.
    pub telemetry: Option<TelemetryReading>,
}

/// `at - 10s .. at + 5s` (spec/04 §4.3), clamped to `0` so an alert in the
/// first 10 s of a session doesn't underflow.
pub fn replay_range(at: SampleTime, sample_rate: u32) -> Range<SampleTime> {
    let pre = u64::from(sample_rate) * 10;
    let post = u64::from(sample_rate) * 5;
    at.saturating_sub(pre)..at.saturating_add(post)
}

/// A Schmitt-trigger-with-dwell: the raw "is this reading bad" test and the
/// raw "is this reading definitely fine" test are deliberately
/// non-complementary (there's a dead band between them), and each edge needs
/// its condition to hold continuously for its own dwell time before the
/// confirmed `condition` flips — "hysteresis on every kind so alerts don't
/// flap" (spec/04 §4.3).
#[derive(Debug, Clone, Copy)]
struct Hysteresis {
    condition: bool,
    dwell_s: f32,
}

impl Hysteresis {
    fn new() -> Self {
        Self {
            condition: false,
            dwell_s: 0.0,
        }
    }

    /// Advances by `dt_s` and returns the confirmed state after this step.
    fn step(
        &mut self,
        raw_bad: bool,
        raw_fine: bool,
        dt_s: f32,
        trigger_hold_s: f32,
        clear_hold_s: f32,
    ) -> bool {
        let dt_s = dt_s.max(0.0);
        if self.condition {
            if raw_fine {
                self.dwell_s += dt_s;
                if self.dwell_s >= clear_hold_s {
                    self.condition = false;
                    self.dwell_s = 0.0;
                }
            } else {
                self.dwell_s = 0.0;
            }
        } else if raw_bad {
            self.dwell_s += dt_s;
            if self.dwell_s >= trigger_hold_s {
                self.condition = true;
                self.dwell_s = 0.0;
            }
        } else {
            self.dwell_s = 0.0;
        }
        self.condition
    }
}

// Clear-side hysteresis margins/dwell. No trigger-side dwell is defined by
// spec for Peak/Fd (only `silence_hold_s` is spec'd, for Silence); these
// are free constants pending calibration, matching the precedent already
// set for placeholder constants in `mictrace_engine::fd` (M3.5/M3.6/M3.7).
const PEAK_CLEAR_MARGIN_DB: f32 = 1.0;
const PEAK_CLEAR_HOLD_S: f32 = 2.0;
const FD_CLEAR_MARGIN: f32 = 5.0;
const FD_CLEAR_HOLD_S: f32 = 2.0;
const SILENCE_CLEAR_MARGIN_DB: f32 = 3.0;
const SILENCE_CLEAR_HOLD_S: f32 = 1.0;
// Telemetry-driven kinds poll at 500ms-1-4Hz (spec/04 §4.5), an order of
// magnitude coarser than the audio-domain kinds above, so a slightly wider
// clear margin/hold matters more here to avoid flapping on ordinary receiver
// jitter -- still free constants pending calibration, same precedent as the
// margins/holds above.
const BATTERY_CLEAR_MARGIN_PCT: u8 = 5;
const BATTERY_CLEAR_HOLD_S: f32 = 2.0;
const RF_CLEAR_MARGIN_DBM: i16 = 5;
const RF_CLEAR_HOLD_S: f32 = 2.0;

// --- RF-correlation fusion (TODO M5.6, spec/08 §8.3) ------------------------

/// spec/08 §8.3: "look up RF A/B and quality over the surrounding ±2 s".
pub const RF_FUSION_WINDOW_S: f32 = 2.0;

/// spec/08 §8.3's "quality drop" clause has no numeric threshold anywhere in
/// spec (unlike `rf_min_dbm`, which is a real `AlertThresholds` field);
/// `quality` is a receiver-normalized 0-5 scale (spec/04 §4.5) and this rule
/// only needs "clearly bad", not an operator-tunable value, so this is a free
/// constant — same precedent as `PEAK_CLEAR_MARGIN_DB` etc. above — rather
/// than a new `AlertThresholds` field, which would mean wire/proto churn for
/// a number nothing lets an operator configure.
/// `mictrace_telemetry::mock::Effect::CarrierLoss` forces quality to 0 and
/// `Effect::QualityTo` can set any 0-5 value directly; 1 reads as "badly
/// degraded" without requiring a full carrier loss.
const FUSION_QUALITY_DROP_MAX: u8 = 1;

/// `RF_FUSION_WINDOW_S` converted to samples at `sample_rate`, rounded to
/// the nearest sample.
fn fusion_window_samples(sample_rate: u32) -> SampleTime {
    (f64::from(sample_rate) * f64::from(RF_FUSION_WINDOW_S)).round() as SampleTime
}

/// spec/08 §8.3: only an FD event fuses with telemetry — see this module's
/// top-of-file doc comment for why `Peak`/`Silence` (level-domain, not FD)
/// and `Battery`/`LowRf` (the RF signal itself) are excluded.
fn fusable(kind: AlertKind) -> bool {
    matches!(kind, AlertKind::Fd)
}

/// spec/08 §8.3's per-sample "RF dip" test: either antenna below
/// `rf_min_dbm`, a quality drop, or lost carrier.
fn is_rf_dip(thresholds: &AlertThresholds, reading: &TelemetryReading) -> bool {
    let worst_rf_dbm = [reading.rf_a_dbm, reading.rf_b_dbm]
        .into_iter()
        .flatten()
        .min();
    let rf_bad = worst_rf_dbm.is_some_and(|dbm| dbm < thresholds.rf_min_dbm);
    let quality_bad = reading
        .quality
        .is_some_and(|q| q <= FUSION_QUALITY_DROP_MAX);
    !reading.carrier || rf_bad || quality_bad
}

/// spec/08 §8.3's fusion rule, evaluated over one channel's retained
/// telemetry samples inside a ±2 s window: any coincident dip ([`is_rf_dip`])
/// anywhere in the window classifies `RfLink`; telemetry present throughout
/// with no dip classifies `Hardware`; no telemetry at all in the window
/// classifies `Unknown` ("No telemetry bound -> `Unknown`", spec/08 §8.3 —
/// extended here to "no telemetry observed in the window", since a bound but
/// silent/never-polled receiver is observationally identical).
fn classify_window<'a>(
    thresholds: &AlertThresholds,
    samples: impl Iterator<Item = &'a TelemetryReading>,
) -> LikelyCause {
    let mut seen = false;
    for reading in samples {
        seen = true;
        if is_rf_dip(thresholds, reading) {
            return LikelyCause::RfLink;
        }
    }
    if seen {
        LikelyCause::Hardware
    } else {
        LikelyCause::Unknown
    }
}

/// A still-open FD alert that didn't classify `RfLink` at raise time
/// (backward lookback only) — tracked so a dip landing in the *forward* half
/// of spec/08 §8.3's ±2 s window can still upgrade it
/// ([`AlertEngine::advance_pending_fusion`]). Dropped once either a
/// qualifying dip is seen (classification revises to `RfLink`) or
/// `window_close` passes without one (classification stands as already set
/// at raise time — this task's design brief: only upgrades toward `RfLink`
/// are revised, not downgrades).
#[derive(Debug, Clone, Copy)]
struct PendingFusion {
    event_id: u64,
    channel: ChannelId,
    window_start: SampleTime,
    window_close: SampleTime,
}

/// Per-channel/per-kind threshold evaluation, hysteresis, and the
/// `Active -> Acked|Dismissed -> Cleared` lifecycle (spec/04 §4.3).
pub struct AlertEngine {
    sample_rate: u32,
    config: AlertConfig,
    hysteresis: HashMap<(ChannelId, AlertKind), Hysteresis>,
    /// The currently-open (not yet `Cleared`) alert's index into `events`
    /// for each `(channel, kind)` that has one.
    open: HashMap<(ChannelId, AlertKind), usize>,
    /// Full history, insertion order; an event's `id` is its index.
    events: Vec<AlertEvent>,
    /// Per-channel retained telemetry, oldest-first, pruned to the last
    /// `RF_FUSION_WINDOW_S` on every push (TODO M5.6, spec/08 §8.3) — the
    /// backward half of the fusion window an Fd event classifies from at
    /// raise time.
    telemetry_ring: HashMap<ChannelId, Vec<(SampleTime, TelemetryReading)>>,
    /// FD events still eligible for a forward-window upgrade to `RfLink`.
    pending_fusion: Vec<PendingFusion>,
    /// Events whose `likely_cause` was just revised, awaiting
    /// [`AlertEngine::drain_cause_revisions`].
    revisions: Vec<AlertEvent>,
}

impl AlertEngine {
    pub fn new(sample_rate: u32, config: AlertConfig) -> Self {
        Self {
            sample_rate,
            config,
            hysteresis: HashMap::new(),
            open: HashMap::new(),
            events: Vec::new(),
            telemetry_ring: HashMap::new(),
            pending_fusion: Vec::new(),
            revisions: Vec::new(),
        }
    }

    pub fn config(&self) -> &AlertConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut AlertConfig {
        &mut self.config
    }

    /// Look up an event (any status) by id.
    pub fn event(&self, id: u64) -> Option<&AlertEvent> {
        self.events.get(id as usize)
    }

    /// All events ever raised, oldest first.
    pub fn all_events(&self) -> &[AlertEvent] {
        &self.events
    }

    /// Events not yet `Cleared` (`Active`, `Acked`, or `Dismissed`) — what
    /// an alerts panel shows (spec/05 §5.8).
    pub fn open_events(&self) -> impl Iterator<Item = &AlertEvent> {
        self.events
            .iter()
            .filter(|e| !matches!(e.status, AlertStatus::Cleared))
    }

    /// Feeds one channel's fresh reading through Peak/Fd/Silence threshold
    /// and hysteresis evaluation, returning any alerts that newly fired this
    /// call (rising edges only — clears and later Ack/Dismiss transitions
    /// are visible via [`Self::event`]/[`Self::open_events`], not this
    /// return value, since a host driving many channels per evaluation pass
    /// mostly cares about "what just started" for sounds/notifications).
    pub fn evaluate(&mut self, reading: &ChannelReading) -> Vec<AlertEvent> {
        let thresholds = self.config.thresholds_for(reading.channel, reading.group);
        let mut fired = Vec::new();

        // Fusion bookkeeping (TODO M5.6, spec/08 §8.3): recorded before any
        // kind evaluates below so a dip landing in *this exact* reading is
        // already visible to an Fd alert that fires this same call (a
        // coincident dip and dropout in the same tick must classify
        // `RfLink` immediately, not on the next call), and so any FD event
        // still awaiting a forward-window upgrade
        // (`self.pending_fusion`) gets checked against the freshest sample.
        if let Some(telemetry) = reading.telemetry {
            self.push_telemetry_sample(reading.channel, reading.at, telemetry);
        }
        self.advance_pending_fusion(reading.channel, reading.at, thresholds);

        if let Some(meter) = reading.meter {
            if let Some(e) = self.step_kind(
                reading.channel,
                AlertKind::Peak,
                reading.at,
                reading.dt_s,
                meter.peak_db,
                meter.peak_db >= thresholds.peak_dbfs,
                meter.peak_db < thresholds.peak_dbfs - PEAK_CLEAR_MARGIN_DB,
                0.0,
                PEAK_CLEAR_HOLD_S,
                thresholds,
            ) {
                fired.push(e);
            }

            if let Some(e) = self.step_kind(
                reading.channel,
                AlertKind::Silence,
                reading.at,
                reading.dt_s,
                meter.rms_db,
                meter.rms_db <= thresholds.silence_dbfs,
                meter.rms_db > thresholds.silence_dbfs + SILENCE_CLEAR_MARGIN_DB,
                f32::from(thresholds.silence_hold_s),
                SILENCE_CLEAR_HOLD_S,
                thresholds,
            ) {
                fired.push(e);
            }
        }

        if let Some(score) = reading.fd_score {
            let threshold = f32::from(thresholds.fd_score);
            if let Some(e) = self.step_kind(
                reading.channel,
                AlertKind::Fd,
                reading.at,
                reading.dt_s,
                score,
                score >= threshold,
                score < threshold - FD_CLEAR_MARGIN,
                0.0,
                FD_CLEAR_HOLD_S,
                thresholds,
            ) {
                fired.push(e);
            }
        }

        if let Some(telemetry) = reading.telemetry {
            // `AlertKind::Battery`, spec/04 §4.3: `battery_min: u8 // default
            // 20% (or bars, per receiver scale)`. A `None` reading (this
            // protocol/tick didn't report battery) is skipped entirely
            // rather than treated as bad or good -- "battery unknown never
            // alerts", and it also leaves the hysteresis dwell exactly
            // where it was rather than resetting it on a momentary gap.
            if let Some(battery) = telemetry.battery {
                if let Some(e) = self.step_kind(
                    reading.channel,
                    AlertKind::Battery,
                    reading.at,
                    reading.dt_s,
                    f32::from(battery),
                    battery < thresholds.battery_min,
                    battery
                        >= thresholds
                            .battery_min
                            .saturating_add(BATTERY_CLEAR_MARGIN_PCT),
                    0.0,
                    BATTERY_CLEAR_HOLD_S,
                    thresholds,
                ) {
                    fired.push(e);
                }
            }

            // `AlertKind::LowRf`, spec/04 §4.3: `rf_min_dbm: i16 // default
            // -85`. spec/08 §8.3's RF-correlation-fusion rule reads "**RF
            // dip coincident** (either antenna below `rf_min_dbm` or
            // quality drop)" -- reused here as the direct threshold test:
            // "either" is worst-antenna-below-threshold, not
            // best-antenna (a diversity receiver picking its stronger
            // antenna doesn't mean a weak one isn't itself a real problem
            // worth surfacing). `quality` isn't part of `AlertThresholds`
            // (no spec'd threshold field for it), so it isn't consulted
            // here.
            //
            // Carrier loss: neither spec/04 §4.3 nor spec/08 §8.3 assigns
            // `carrier: false` to a specific `AlertKind` -- per this task's
            // design brief, it contributes to `LowRf`: a lost carrier is a
            // strictly worse condition than a merely-weak one, and RF is
            // the only kind spec's telemetry model connects to a carrier
            // signal at all.
            let worst_rf_dbm: Option<i16> = [telemetry.rf_a_dbm, telemetry.rf_b_dbm]
                .into_iter()
                .flatten()
                .min();
            // Only evaluate when there's actually a signal to evaluate:
            // either an antenna reading, or an explicit carrier-loss flag.
            // A channel whose protocol reports neither (carrier `true` with
            // both antennas `None`) has nothing to test, same "skip rather
            // than guess" rule the battery branch above follows.
            if !telemetry.carrier || worst_rf_dbm.is_some() {
                let raw_bad = !telemetry.carrier
                    || worst_rf_dbm.is_some_and(|dbm| dbm < thresholds.rf_min_dbm);
                let raw_fine = telemetry.carrier
                    && worst_rf_dbm.is_none_or(|dbm| {
                        dbm >= thresholds.rf_min_dbm.saturating_add(RF_CLEAR_MARGIN_DBM)
                    });
                let value = worst_rf_dbm.map_or(f32::NEG_INFINITY, f32::from);
                if let Some(e) = self.step_kind(
                    reading.channel,
                    AlertKind::LowRf,
                    reading.at,
                    reading.dt_s,
                    value,
                    raw_bad,
                    raw_fine,
                    0.0,
                    RF_CLEAR_HOLD_S,
                    thresholds,
                ) {
                    fired.push(e);
                }
            }
        }

        fired
    }

    #[allow(clippy::too_many_arguments)]
    fn step_kind(
        &mut self,
        channel: ChannelId,
        kind: AlertKind,
        at: SampleTime,
        dt_s: f32,
        value: f32,
        raw_bad: bool,
        raw_fine: bool,
        trigger_hold_s: f32,
        clear_hold_s: f32,
        thresholds: AlertThresholds,
    ) -> Option<AlertEvent> {
        let key = (channel, kind);
        let hysteresis = self.hysteresis.entry(key).or_insert_with(Hysteresis::new);
        let was_active = hysteresis.condition;
        let now_active = hysteresis.step(raw_bad, raw_fine, dt_s, trigger_hold_s, clear_hold_s);

        if !was_active && now_active {
            let id = self.events.len() as u64;
            // RF-correlation fusion (TODO M5.6, spec/08 §8.3): classified
            // from the backward half of the ±2 s window at raise time;
            // `Battery`/`LowRf`/`Peak`/`Silence` events (`fusable` is
            // `false`) stay `Unknown`, spec's own v1 default.
            let likely_cause = if fusable(kind) {
                self.classify_and_register_pending(id, channel, at, thresholds)
            } else {
                LikelyCause::Unknown
            };
            let event = AlertEvent {
                id,
                kind,
                channel,
                at,
                value,
                replay_range: replay_range(at, self.sample_rate),
                likely_cause,
                status: AlertStatus::Active,
            };
            self.events.push(event.clone());
            self.open.insert(key, id as usize);
            return Some(event);
        }

        if was_active && !now_active {
            if let Some(&idx) = self.open.get(&key) {
                if let Some(event) = self.events.get_mut(idx) {
                    event.status = AlertStatus::Cleared;
                }
                self.open.remove(&key);
            }
        }

        None
    }

    /// Appends this tick's telemetry to `channel`'s ring, pruned to the
    /// backward half of spec/08 §8.3's ±2 s fusion window (older samples can
    /// never be part of a *future* Fd event's lookback, so they're dropped
    /// eagerly rather than left to grow unbounded — this crate does ordinary
    /// allocation, but "ordinary" doesn't mean "unbounded").
    fn push_telemetry_sample(
        &mut self,
        channel: ChannelId,
        at: SampleTime,
        reading: TelemetryReading,
    ) {
        let window = fusion_window_samples(self.sample_rate);
        let ring = self.telemetry_ring.entry(channel).or_default();
        ring.push((at, reading));
        let cutoff = at.saturating_sub(window);
        ring.retain(|(t, _)| *t >= cutoff);
    }

    /// The backward-lookback classification for a freshly-firing Fd event
    /// (spec/08 §8.3), and — if that didn't already resolve `RfLink` —
    /// registers the event as [`PendingFusion`] so a dip landing in the
    /// forward half of the window can still upgrade it
    /// ([`Self::advance_pending_fusion`]).
    fn classify_and_register_pending(
        &mut self,
        event_id: u64,
        channel: ChannelId,
        at: SampleTime,
        thresholds: AlertThresholds,
    ) -> LikelyCause {
        let window = fusion_window_samples(self.sample_rate);
        let window_start = at.saturating_sub(window);
        let cause = {
            let ring = self.telemetry_ring.get(&channel);
            classify_window(
                &thresholds,
                ring.into_iter()
                    .flatten()
                    .filter(|(t, _)| *t >= window_start && *t <= at)
                    .map(|(_, r)| r),
            )
        };
        if cause != LikelyCause::RfLink {
            self.pending_fusion.push(PendingFusion {
                event_id,
                channel,
                window_start,
                window_close: at.saturating_add(window),
            });
        }
        cause
    }

    /// Re-checks every still-pending Fd event on `channel` against its
    /// window as of `at` (spec/08 §8.3, TODO M5.6): a qualifying dip
    /// anywhere in `[window_start, min(at, window_close)]` revises the
    /// event's `likely_cause` to `RfLink` (queued for
    /// [`Self::drain_cause_revisions`]) and drops it from `pending_fusion`;
    /// otherwise, once `at` passes `window_close` without one, the event is
    /// dropped unchanged — the classification already set at raise time
    /// stands (only upgrades toward `RfLink` are revised, never downgrades;
    /// see [`PendingFusion`]'s doc comment).
    fn advance_pending_fusion(
        &mut self,
        channel: ChannelId,
        at: SampleTime,
        thresholds: AlertThresholds,
    ) {
        if self.pending_fusion.iter().all(|p| p.channel != channel) {
            return;
        }
        let ring = self
            .telemetry_ring
            .get(&channel)
            .cloned()
            .unwrap_or_default();
        let mut to_revise = Vec::new();
        let mut still_pending = Vec::with_capacity(self.pending_fusion.len());
        for pending in self.pending_fusion.drain(..) {
            if pending.channel != channel {
                still_pending.push(pending);
                continue;
            }
            let end = at.min(pending.window_close);
            let cause = classify_window(
                &thresholds,
                ring.iter()
                    .filter(|(t, _)| *t >= pending.window_start && *t <= end)
                    .map(|(_, r)| r),
            );
            if cause == LikelyCause::RfLink {
                to_revise.push(pending.event_id);
            } else if at < pending.window_close {
                still_pending.push(pending);
            }
        }
        self.pending_fusion = still_pending;
        for id in to_revise {
            if let Some(event) = self.events.get_mut(id as usize) {
                if event.likely_cause != LikelyCause::RfLink {
                    event.likely_cause = LikelyCause::RfLink;
                    self.revisions.push(event.clone());
                }
            }
        }
    }

    /// Drains any `AlertEvent`s whose `likely_cause` was just revised to
    /// `RfLink` by [`Self::advance_pending_fusion`] (TODO M5.6, spec/08
    /// §8.3) — the revision must reach clients the same way a fresh fire or
    /// a clear does, so the host broadcasts each of these as a
    /// `DeltaPayload::AlertUpdated`, exactly like `evaluate`'s own
    /// newly-fired return value. Call once per evaluation pass, after every
    /// channel's `evaluate()` this cycle.
    pub fn drain_cause_revisions(&mut self) -> Vec<AlertEvent> {
        std::mem::take(&mut self.revisions)
    }

    /// `Active -> Acked { by }`. Errors if the alert doesn't exist or isn't
    /// currently `Active`.
    pub fn ack(&mut self, id: u64, by: impl Into<String>) -> Result<(), AlertError> {
        self.transition(id, AlertStatus::Acked { by: by.into() })
    }

    /// `Active -> Dismissed { by }`. Errors if the alert doesn't exist or
    /// isn't currently `Active`.
    pub fn dismiss(&mut self, id: u64, by: impl Into<String>) -> Result<(), AlertError> {
        self.transition(id, AlertStatus::Dismissed { by: by.into() })
    }

    fn transition(&mut self, id: u64, new_status: AlertStatus) -> Result<(), AlertError> {
        let event = self
            .events
            .get_mut(id as usize)
            .ok_or(AlertError::NotFound(id))?;
        if !matches!(event.status, AlertStatus::Active) {
            return Err(AlertError::NotActive(id));
        }
        event.status = new_status;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(peak_db: f32, rms_db: f32) -> MeterFrame {
        MeterFrame {
            channel: 0,
            rms_db,
            peak_db,
            clip: false,
        }
    }

    fn reading(channel: ChannelId, at: SampleTime, dt_s: f32, meter: MeterFrame) -> ChannelReading {
        ChannelReading {
            channel,
            group: None,
            at,
            dt_s,
            meter: Some(meter),
            fd_score: None,
            telemetry: None,
        }
    }

    fn telemetry(
        battery: Option<u8>,
        rf_a_dbm: Option<i16>,
        rf_b_dbm: Option<i16>,
        carrier: bool,
    ) -> TelemetryReading {
        telemetry_with_quality(battery, rf_a_dbm, rf_b_dbm, carrier, None)
    }

    fn telemetry_with_quality(
        battery: Option<u8>,
        rf_a_dbm: Option<i16>,
        rf_b_dbm: Option<i16>,
        carrier: bool,
        quality: Option<u8>,
    ) -> TelemetryReading {
        TelemetryReading {
            battery,
            rf_a_dbm,
            rf_b_dbm,
            carrier,
            quality,
        }
    }

    fn telemetry_reading(
        channel: ChannelId,
        at: SampleTime,
        dt_s: f32,
        telemetry: TelemetryReading,
    ) -> ChannelReading {
        ChannelReading {
            channel,
            group: None,
            at,
            dt_s,
            meter: None,
            fd_score: None,
            telemetry: Some(telemetry),
        }
    }

    #[test]
    fn thresholds_default_matches_spec() {
        let t = AlertThresholds::default();
        assert_eq!(t.peak_dbfs, -1.0);
        assert_eq!(t.fd_score, 60);
        assert_eq!(t.silence_dbfs, -60.0);
        assert_eq!(t.silence_hold_s, 10);
        assert_eq!(t.battery_min, 20);
        assert_eq!(t.rf_min_dbm, -85);
    }

    /// Show files / project files written before the SCP -> FD rename used
    /// the old field/variant names on disk. `#[serde(alias = ...)]` must
    /// keep those old names loadable indefinitely.
    #[test]
    fn deserializes_pre_rename_scp_field_and_variant_names() {
        let thresholds: AlertThresholds = serde_json::from_str(
            r#"{"peak_dbfs":-1.0,"scp_score":60,"silence_dbfs":-60.0,"silence_hold_s":10,"battery_min":20,"rf_min_dbm":-85}"#,
        )
        .expect("old-name AlertThresholds JSON must still deserialize");
        assert_eq!(thresholds.fd_score, 60);

        let kind: AlertKind = serde_json::from_str(r#""Scp""#)
            .expect("old-name AlertKind JSON must still deserialize");
        assert_eq!(kind, AlertKind::Fd);
    }

    #[test]
    fn resolves_channel_override_before_group_before_global() {
        let mut config = AlertConfig::new(AlertThresholds {
            peak_dbfs: -1.0,
            ..AlertThresholds::default()
        });
        config.group_overrides.insert(
            7,
            AlertThresholds {
                peak_dbfs: -3.0,
                ..AlertThresholds::default()
            },
        );
        config.channel_overrides.insert(
            2,
            AlertThresholds {
                peak_dbfs: -6.0,
                ..AlertThresholds::default()
            },
        );

        // Channel 2 has its own override, wins even though it's in group 7.
        assert_eq!(config.thresholds_for(2, Some(7)).peak_dbfs, -6.0);
        // Channel 3 has no override, falls back to its group's.
        assert_eq!(config.thresholds_for(3, Some(7)).peak_dbfs, -3.0);
        // Channel 4, no channel override, no group -> global.
        assert_eq!(config.thresholds_for(4, None).peak_dbfs, -1.0);
        // Channel 5, group given but unbound -> global.
        assert_eq!(config.thresholds_for(5, Some(99)).peak_dbfs, -1.0);
    }

    #[test]
    fn replay_range_is_at_minus_10s_plus_5s() {
        let range = replay_range(480_000, 48_000); // at = 10s in
        assert_eq!(range.start, 0);
        assert_eq!(range.end, 480_000 + 5 * 48_000);

        let range = replay_range(48_000_000, 48_000); // at = 1000s in
        assert_eq!(range.start, 48_000_000 - 10 * 48_000);
        assert_eq!(range.end, 48_000_000 + 5 * 48_000);
    }

    #[test]
    fn replay_range_saturates_at_zero_near_session_start() {
        let range = replay_range(100, 48_000);
        assert_eq!(range.start, 0, "must not underflow u64");
        assert_eq!(range.end, 100 + 5 * 48_000);
    }

    #[test]
    fn peak_alert_fires_immediately_on_threshold_cross() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&reading(1, 100, 0.1, meter(-0.5, -10.0)));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Peak);
        assert_eq!(fired[0].status, AlertStatus::Active);
        assert_eq!(fired[0].value, -0.5);
        assert_eq!(fired[0].likely_cause, LikelyCause::Unknown);
    }

    #[test]
    fn peak_alert_does_not_flap_on_brief_dip_below_threshold() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)));
        let id = fired[0].id;

        // Dips just under the trigger threshold but still inside the
        // hysteresis dead band (not past the clear margin) -- must not clear.
        let fired = engine.evaluate(&reading(1, 4_800, 0.1, meter(-1.5, -10.0)));
        assert!(fired.is_empty());
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Active);
    }

    #[test]
    fn peak_alert_clears_after_sustained_recovery_past_the_margin() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)));
        let id = fired[0].id;

        // Past the clear margin (-1.0 default threshold - 1.0dB margin =
        // -2.0), but needs to hold for PEAK_CLEAR_HOLD_S (2s) first.
        engine.evaluate(&reading(1, 4_800, 1.0, meter(-10.0, -10.0)));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Active);

        engine.evaluate(&reading(1, 9_600, 1.5, meter(-10.0, -10.0)));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Cleared);
    }

    #[test]
    fn cleared_alert_can_fire_again_as_a_new_event() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let first = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.evaluate(&reading(1, 48_000, 3.0, meter(-10.0, -10.0)));
        assert_eq!(engine.event(first).unwrap().status, AlertStatus::Cleared);

        let fired = engine.evaluate(&reading(1, 96_000, 0.1, meter(-0.5, -10.0)));
        assert_eq!(fired.len(), 1);
        assert_ne!(fired[0].id, first, "must be a distinct new alert");
        assert_eq!(fired[0].status, AlertStatus::Active);
    }

    #[test]
    fn silence_alert_requires_hold_duration_before_firing() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        // Peak held well clear of its own threshold so only Silence is under
        // test here. silence_hold_s default is 10; feed 9s worth first.
        let fired = engine.evaluate(&reading(1, 0, 9.0, meter(-20.0, -70.0)));
        assert!(fired.is_empty(), "must not fire before the hold elapses");

        let fired = engine.evaluate(&reading(1, 432_000, 1.5, meter(-20.0, -70.0)));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Silence);
        assert_eq!(fired[0].value, -70.0);
    }

    #[test]
    fn silence_alert_resets_hold_timer_on_interruption() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&reading(1, 0, 9.0, meter(-20.0, -70.0)));
        assert!(fired.is_empty());

        // A loud moment interrupts the silence before the hold completes
        // (peak still held clear of its own threshold).
        let fired = engine.evaluate(&reading(1, 432_000, 0.1, meter(-20.0, -6.0)));
        assert!(fired.is_empty());

        // Even after another 9s of quiet, the timer restarted -- still no fire.
        let fired = engine.evaluate(&reading(1, 800_000, 9.0, meter(-20.0, -70.0)));
        assert!(
            fired.is_empty(),
            "hold timer must have reset on interruption"
        );
    }

    #[test]
    fn fd_alert_fires_on_threshold_and_clears_past_margin() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let mut r = reading(1, 0, 0.1, meter(-20.0, -20.0));
        r.fd_score = Some(75.0); // default threshold is 60
        let fired = engine.evaluate(&r);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Fd);
        assert_eq!(fired[0].value, 75.0);
        let id = fired[0].id;

        // Below 60 - 5 margin (55), held for FD_CLEAR_HOLD_S.
        let mut clear = reading(1, 48_000, 3.0, meter(-20.0, -20.0));
        clear.fd_score = Some(10.0);
        engine.evaluate(&clear);
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Cleared);
    }

    #[test]
    fn evaluate_without_meter_or_fd_produces_no_alerts() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let r = ChannelReading {
            channel: 1,
            group: None,
            at: 0,
            dt_s: 0.1,
            meter: None,
            fd_score: None,
            telemetry: None,
        };
        assert!(engine.evaluate(&r).is_empty());
    }

    #[test]
    fn battery_alert_fires_immediately_on_threshold_cross() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let r = telemetry_reading(1, 0, 0.1, telemetry(Some(15), None, None, true));
        let fired = engine.evaluate(&r);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Battery);
        assert_eq!(fired[0].status, AlertStatus::Active);
        assert_eq!(fired[0].value, 15.0);
        assert_eq!(fired[0].likely_cause, LikelyCause::Unknown);
    }

    #[test]
    fn battery_alert_does_not_flap_while_recovered_reading_is_still_in_the_dead_band() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&telemetry_reading(
            1,
            0,
            0.1,
            telemetry(Some(15), None, None, true),
        ));
        let id = fired[0].id;

        // 22% is back above the 20% trigger threshold but still short of the
        // clear margin (20 + 5 = 25) -- must not clear.
        let fired = engine.evaluate(&telemetry_reading(
            1,
            48_000,
            1.0,
            telemetry(Some(22), None, None, true),
        ));
        assert!(fired.is_empty());
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Active);
    }

    #[test]
    fn battery_alert_clears_after_sustained_recovery_past_the_margin() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&telemetry_reading(
            1,
            0,
            0.1,
            telemetry(Some(15), None, None, true),
        ));
        let id = fired[0].id;

        // Past the clear margin (25%), but needs to hold for
        // BATTERY_CLEAR_HOLD_S (2s) first.
        engine.evaluate(&telemetry_reading(
            1,
            48_000,
            1.0,
            telemetry(Some(90), None, None, true),
        ));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Active);

        engine.evaluate(&telemetry_reading(
            1,
            96_000,
            1.5,
            telemetry(Some(90), None, None, true),
        ));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Cleared);
    }

    #[test]
    fn battery_unknown_never_alerts() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        // `battery: None` (this protocol/tick didn't report it) alongside an
        // otherwise-healthy RF reading -- must not raise `Battery`, and must
        // not synthesize a fake 0%.
        let r = telemetry_reading(1, 0, 0.1, telemetry(None, Some(-40), Some(-40), true));
        assert!(engine.evaluate(&r).is_empty());
    }

    #[test]
    fn lowrf_alert_fires_when_either_antenna_dips_below_threshold() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        // Antenna A is well below -85 dBm even though B is strong -- "either
        // antenna below rf_min_dbm" (spec/08 §8.3) fires on the worse one.
        let r = telemetry_reading(1, 0, 0.1, telemetry(None, Some(-95), Some(-40), true));
        let fired = engine.evaluate(&r);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::LowRf);
        assert_eq!(fired[0].value, -95.0);
    }

    #[test]
    fn lowrf_alert_clears_once_both_antennas_recover_past_the_margin_and_hold() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&telemetry_reading(
            1,
            0,
            0.1,
            telemetry(None, Some(-95), Some(-40), true),
        ));
        let id = fired[0].id;

        // -80 is still inside the dead band (threshold -85, margin 5 -> -80
        // is the boundary, not past it) -- must not clear yet.
        engine.evaluate(&telemetry_reading(
            1,
            48_000,
            1.0,
            telemetry(None, Some(-79), Some(-40), true),
        ));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Active);

        engine.evaluate(&telemetry_reading(
            1,
            96_000,
            1.5,
            telemetry(None, Some(-70), Some(-40), true),
        ));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Cleared);
    }

    #[test]
    fn lowrf_alert_fires_on_carrier_loss_even_with_strong_antenna_readings() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let r = telemetry_reading(1, 0, 0.1, telemetry(None, Some(-40), Some(-40), false));
        let fired = engine.evaluate(&r);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::LowRf);

        // Carrier returns and antennas stay strong, held past
        // RF_CLEAR_HOLD_S -- clears.
        let id = fired[0].id;
        engine.evaluate(&telemetry_reading(
            1,
            48_000,
            1.0,
            telemetry(None, Some(-40), Some(-40), true),
        ));
        engine.evaluate(&telemetry_reading(
            1,
            96_000,
            1.5,
            telemetry(None, Some(-40), Some(-40), true),
        ));
        assert_eq!(engine.event(id).unwrap().status, AlertStatus::Cleared);
    }

    #[test]
    fn lowrf_produces_no_alert_when_carrier_present_and_no_antenna_reading_at_all() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        // Carrier true, no rf_a/rf_b reported by this protocol -- nothing to
        // evaluate, must not fire (and must not fabricate a value).
        let r = telemetry_reading(1, 0, 0.1, telemetry(Some(80), None, None, true));
        assert!(engine.evaluate(&r).is_empty());
    }

    #[test]
    fn telemetry_alerts_respect_per_channel_threshold_overrides() {
        let mut config = AlertConfig::default();
        config.channel_overrides.insert(
            2,
            AlertThresholds {
                battery_min: 50,
                rf_min_dbm: -60,
                ..AlertThresholds::default()
            },
        );
        let mut engine = AlertEngine::new(48_000, config);

        // Channel 2's override (battery_min 50) fires at 40%, which is
        // above the global default (20%).
        let fired = engine.evaluate(&telemetry_reading(
            2,
            0,
            0.1,
            telemetry(Some(40), None, None, true),
        ));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AlertKind::Battery);

        // Channel 3 has no override -- same 40% reading is fine against the
        // global 20% default.
        let fired = engine.evaluate(&telemetry_reading(
            3,
            0,
            0.1,
            telemetry(Some(40), None, None, true),
        ));
        assert!(fired.is_empty());
    }

    #[test]
    fn ack_transitions_active_to_acked_and_persists_by() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let id = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.ack(id, "Cole").unwrap();
        assert_eq!(
            engine.event(id).unwrap().status,
            AlertStatus::Acked { by: "Cole".into() }
        );
    }

    #[test]
    fn dismiss_transitions_active_to_dismissed() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let id = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.dismiss(id, "Cole").unwrap();
        assert_eq!(
            engine.event(id).unwrap().status,
            AlertStatus::Dismissed { by: "Cole".into() }
        );
    }

    #[test]
    fn ack_unknown_id_errors_not_found() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        assert_eq!(engine.ack(42, "Cole"), Err(AlertError::NotFound(42)));
    }

    #[test]
    fn ack_on_already_acked_alert_errors_not_active() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let id = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.ack(id, "Cole").unwrap();
        assert_eq!(engine.ack(id, "Dana"), Err(AlertError::NotActive(id)));
    }

    #[test]
    fn acked_alert_still_clears_when_condition_resolves() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let id = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.ack(id, "Cole").unwrap();
        assert_eq!(
            engine.event(id).unwrap().status,
            AlertStatus::Acked { by: "Cole".into() }
        );

        engine.evaluate(&reading(1, 48_000, 1.0, meter(-10.0, -10.0)));
        engine.evaluate(&reading(1, 96_000, 1.5, meter(-10.0, -10.0)));
        assert_eq!(
            engine.event(id).unwrap().status,
            AlertStatus::Cleared,
            "Acked -> Cleared per spec/04 §4.3's lifecycle"
        );
    }

    #[test]
    fn dismissed_alert_still_clears_when_condition_resolves() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let id = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.dismiss(id, "Cole").unwrap();

        engine.evaluate(&reading(1, 48_000, 1.0, meter(-10.0, -10.0)));
        engine.evaluate(&reading(1, 96_000, 1.5, meter(-10.0, -10.0)));
        assert_eq!(
            engine.event(id).unwrap().status,
            AlertStatus::Cleared,
            "Dismissed -> Cleared per spec/04 §4.3's lifecycle"
        );
    }

    #[test]
    fn multiple_channels_track_independent_hysteresis_state() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired1 = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)));
        let fired2 = engine.evaluate(&reading(2, 0, 0.1, meter(-40.0, -10.0)));
        assert_eq!(fired1.len(), 1);
        assert!(
            fired2.is_empty(),
            "channel 2 never crossed the peak threshold"
        );

        // Channel 2 still hasn't fired even after channel 1 clears.
        engine.evaluate(&reading(1, 48_000, 1.0, meter(-10.0, -10.0)));
        engine.evaluate(&reading(1, 96_000, 1.5, meter(-10.0, -10.0)));
        assert!(!engine.open_events().any(|e| e.channel == 1));
    }

    #[test]
    fn open_events_excludes_cleared_but_includes_acked_and_dismissed() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let id = engine.evaluate(&reading(1, 0, 0.1, meter(-0.5, -10.0)))[0].id;
        engine.ack(id, "Cole").unwrap();
        assert!(engine.open_events().any(|e| e.id == id));

        engine.evaluate(&reading(1, 48_000, 1.0, meter(-10.0, -10.0)));
        engine.evaluate(&reading(1, 96_000, 1.5, meter(-10.0, -10.0)));
        assert!(!engine.open_events().any(|e| e.id == id));
    }

    // --- TODO M5.6: RF-correlation fusion (spec/08 §8.3) --------------------

    fn fd_reading(
        channel: ChannelId,
        at: SampleTime,
        dt_s: f32,
        fd_score: f32,
        telemetry: Option<TelemetryReading>,
    ) -> ChannelReading {
        ChannelReading {
            channel,
            group: None,
            at,
            dt_s,
            meter: None,
            fd_score: Some(fd_score),
            telemetry,
        }
    }

    /// Well below the default `rf_min_dbm` (-85) on both antennas.
    fn dipped_telemetry() -> TelemetryReading {
        telemetry(Some(90), Some(-95), Some(-98), true)
    }

    /// Comfortably above the default `rf_min_dbm`, carrier locked.
    fn healthy_telemetry() -> TelemetryReading {
        telemetry(Some(90), Some(-45), Some(-48), true)
    }

    /// The gate test's first half (TODO M5.6, spec/08 §8.3, TODO.md's own
    /// wording: "scripted mock dip ... → classification"): an FD event
    /// firing in the same tick as a qualifying RF dip classifies `RfLink`
    /// immediately, no forward-window wait needed. `mictrace_server::net::
    /// telemetry_poller`'s own tests exercise this same rule end-to-end
    /// through the real `mictrace_telemetry::mock` scripting machinery
    /// (`fusion_end_to_end_scripted_mock_rf_dip_classifies_rflink`) — this
    /// is the pure-core half, preferred per this task's design brief.
    #[test]
    fn fd_fusion_classifies_rflink_when_a_dip_coincides_with_the_firing_tick() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        // A dip this deep also crosses `LowRf`'s own threshold in the same
        // tick (expected, unrelated to fusion) -- find the `Fd` event
        // specifically rather than assuming it's the only one that fired.
        let fired = engine.evaluate(&fd_reading(1, 0, 0.1, 75.0, Some(dipped_telemetry())));
        let fd_event = fired
            .iter()
            .find(|e| e.kind == AlertKind::Fd)
            .expect("Fd alert must fire");
        assert_eq!(fd_event.likely_cause, LikelyCause::RfLink);
    }

    /// The gate test's second half ("... vs. fixture dropout → both
    /// classifications"): an FD event firing with solid, healthy telemetry
    /// through the window classifies `Hardware` — point the tech at the mic,
    /// not the RF. Mirrored end-to-end in `telemetry_poller`'s
    /// `fusion_end_to_end_scripted_mock_healthy_rf_classifies_hardware`.
    #[test]
    fn fd_fusion_classifies_hardware_when_rf_is_solid_through_the_window() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&fd_reading(1, 0, 0.1, 75.0, Some(healthy_telemetry())));
        assert_eq!(fired[0].likely_cause, LikelyCause::Hardware);
    }

    /// spec/08 §8.3: "No telemetry bound -> `Unknown`" (v1's existing
    /// default, preserved by fusion rather than replaced).
    #[test]
    fn fd_fusion_classifies_unknown_when_no_telemetry_is_bound() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&fd_reading(1, 0, 0.1, 75.0, None));
        assert_eq!(fired[0].likely_cause, LikelyCause::Unknown);
    }

    /// A dip more than 2s before the firing tick must not count — it's
    /// pruned from the ring before the backward lookback even runs, so the
    /// event classifies from the healthy telemetry that *is* still in
    /// range, same as if the old dip had never happened.
    #[test]
    fn fd_fusion_dip_just_outside_the_backward_window_does_not_classify_rflink() {
        let sample_rate = 48_000u32;
        let window = u64::from(sample_rate) * 2;
        let mut engine = AlertEngine::new(sample_rate, AlertConfig::default());

        // A dip at t=0; the eventual raise is 1 sample more than 2s later.
        engine.evaluate(&telemetry_reading(1, 0, 0.1, dipped_telemetry()));
        let raise_at = window + 1;
        let fired = engine.evaluate(&fd_reading(
            1,
            raise_at,
            1.0,
            75.0,
            Some(healthy_telemetry()),
        ));
        assert_eq!(fired.len(), 1);
        assert_eq!(
            fired[0].likely_cause,
            LikelyCause::Hardware,
            "a dip just outside the ±2s window must not classify RfLink"
        );
    }

    /// spec/08 §8.3's window "surrounds" the event — this task's design
    /// brief extends that forward: an event raised `Hardware` from a
    /// backward-only lookback can still upgrade to `RfLink` if a dip lands
    /// within the forward 2s, and the revision must be drainable
    /// (`drain_cause_revisions`) the same way a fresh fire is, so the host
    /// can broadcast it to clients (`AlertUpdated`).
    #[test]
    fn fd_fusion_upgrades_to_rflink_when_a_dip_lands_within_the_forward_window() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&fd_reading(1, 0, 0.1, 75.0, Some(healthy_telemetry())));
        let id = fired[0].id;
        assert_eq!(fired[0].likely_cause, LikelyCause::Hardware);
        assert!(engine.drain_cause_revisions().is_empty(), "no revision yet");

        // A dip lands 1.5s later -- still inside the forward half of the
        // ±2s window (window closes at +2s).
        engine.evaluate(&telemetry_reading(1, 72_000, 1.5, dipped_telemetry()));

        let revised = engine.drain_cause_revisions();
        assert_eq!(revised.len(), 1);
        assert_eq!(revised[0].id, id);
        assert_eq!(revised[0].likely_cause, LikelyCause::RfLink);
        assert_eq!(
            engine.event(id).unwrap().likely_cause,
            LikelyCause::RfLink,
            "the stored event itself must reflect the revision too"
        );
    }

    /// The other side of the same coin: once the forward window closes
    /// without ever seeing a dip, the raise-time classification stands
    /// permanently — no revision, ever, even from telemetry read long after
    /// the window closed.
    #[test]
    fn fd_fusion_does_not_upgrade_once_the_forward_window_closes_without_a_dip() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let fired = engine.evaluate(&fd_reading(1, 0, 0.1, 75.0, Some(healthy_telemetry())));
        let id = fired[0].id;
        assert_eq!(fired[0].likely_cause, LikelyCause::Hardware);

        // Still healthy right as the window closes (at = window_close).
        engine.evaluate(&telemetry_reading(1, 96_000, 2.0, healthy_telemetry()));
        assert!(engine.drain_cause_revisions().is_empty());
        assert_eq!(
            engine.event(id).unwrap().likely_cause,
            LikelyCause::Hardware
        );

        // A dip arriving well after the window closed must not retroactively
        // upgrade it.
        engine.evaluate(&telemetry_reading(1, 200_000, 1.0, dipped_telemetry()));
        assert!(engine.drain_cause_revisions().is_empty());
        assert_eq!(
            engine.event(id).unwrap().likely_cause,
            LikelyCause::Hardware
        );
    }

    /// spec/08 §8.3's other RfLink trigger: "quality drop", independent of
    /// antenna dBm (both antennas here are perfectly healthy).
    #[test]
    fn fd_fusion_classifies_rflink_on_a_quality_drop_alone() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let degraded = telemetry_with_quality(Some(90), Some(-45), Some(-48), true, Some(0));
        let fired = engine.evaluate(&fd_reading(1, 0, 0.1, 75.0, Some(degraded)));
        assert_eq!(fired[0].likely_cause, LikelyCause::RfLink);
    }

    /// This task's design brief: only `AlertKind::Fd` fuses.
    /// `Peak`/`Battery`/`LowRf` stay `Unknown` even with a coincident dip in
    /// the ring — Battery/LowRf describe the RF link itself, and Peak is
    /// level-domain, not an FD event.
    #[test]
    fn only_fd_kind_gets_fusion_classification() {
        let mut engine = AlertEngine::new(48_000, AlertConfig::default());
        let mut r = reading(1, 0, 0.1, meter(-0.5, -10.0));
        r.telemetry = Some(TelemetryReading {
            battery: Some(15),
            ..dipped_telemetry()
        });
        let fired = engine.evaluate(&r);
        assert_eq!(fired.len(), 3, "Peak, Battery, and LowRf should all fire");
        for event in &fired {
            assert_eq!(
                event.likely_cause,
                LikelyCause::Unknown,
                "{:?} must never be fused",
                event.kind
            );
        }
    }
}
