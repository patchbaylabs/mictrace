//! Mic inventory & longitudinal health fingerprints (spec/04-data-model.md
//! §4.7, spec/08-fault-detection.md §8.4): `MicAsset`/`ShowFingerprint`
//! persisted types, the qualified-audio accumulation gate, cast-median
//! sensitivity normalization, EWMA+CUSUM drift detection, and the
//! marked-incident count rule — all pure, no I/O, matching this crate's
//! `alerts.rs`/`diagnosis.rs` precedent for spec-cited core modules.
//!
//! > Slow failures (capsule aging, resonance drift, oxidation) are only
//! > visible as trends across shows, and they belong to the _physical mic_,
//! > not the channel it happens to be patched to tonight. (spec/04 §4.7)
//!
//! ## Qualified-audio gate (spec/04 §4.7, spec/08 §8.4)
//!
//! "RMS above the noise floor, carrier present, no active FD event" —
//! implemented in [`FingerprintAccumulator::push`]. A separate, non-gated-by
//! -FD "carrier-present silence" branch feeds `noise_floor_dbfs` (spec's own
//! distinct definition for that one stat).
//!
//! ## Drift detection (spec/08 §8.4)
//!
//! "Deliberately boring statistics: EWMA baseline per stat + CUSUM change
//! detection across shows." [`detect_fingerprint_drift`] runs a one-sided
//! CUSUM per stat against an EWMA baseline that lags the raw series — a
//! genuine sustained drift keeps the residual's sign consistent so the
//! cumulative sum grows past threshold; ordinary noise around a flat mean
//! has the EWMA catch up before the sum can grow, so it keeps resetting to
//! zero (`.max(0.0)`) and never fires. All per-stat slack/threshold/`alpha`
//! constants are free, pending-calibration placeholders — same precedent as
//! `crate::alerts`'s hysteresis margins (spec/08 §8.8 assigns real values to
//! `cargo xtask calibrate` sweeping the seed corpus once fingerprints are in
//! it; hand-tuned numbers here are a reasonable v0, not calibrated data).
//!
//! ## Cast-median sensitivity normalization (spec/04 §4.7, spec/08 §8.4)
//!
//! "absolute level is meaningless — gain structures differ; the median of
//! all active lavs on the same show is the reference." A mic's raw
//! accumulated level is *not* itself a `ShowFingerprint` field —
//! [`finalize_show_fingerprints`] takes every mic-linked channel's
//! [`RawFingerprint`] for one show together and computes `rel_sensitivity_db`
//! against their median. A uniform gain-structure shift across the whole
//! cast (someone rides the board gain up 6 dB for everyone) shifts every
//! `raw_level_dbfs` by the same amount, which shifts the median by the same
//! amount too, so it cancels in the subtraction — the required negative
//! test (`cast_median_shift_does_not_trigger_drift`, below) exercises
//! exactly this.
//!
//! ## Marked-incident rule (spec/04 §4.7, spec/08 §8.4)
//!
//! "N `MarkedEvent`s resolving to one asset within a window (default 3
//! within 14 days, configurable) raises the same advisory." `MarkedEvent`
//! only carries a session-relative `SampleTime` (`crate::marked_events`'s
//! own doc comment: different show sessions each restart their own sample
//! clock at zero), so there is no single continuous clock to window across
//! shows here. [`marked_incident_advisory`] takes each qualifying mark's
//! already-resolved calendar [`Date`] directly — the host (which already
//! knows what calendar day today's show is) resolves that, mirroring
//! `MarkedEvent::create`'s identical "caller supplies a resolved snapshot"
//! pattern for `mic_link`.
//!
//! ## Advisory surface — a deliberate deviation from `AlertKind`
//!
//! spec/04 §4.3 describes advisories as "a separate non-urgent class ...
//! never tints strips or plays sounds: it lands in the alerts panel and as
//! an auto Notebook entry only" but never gives them their own wire struct
//! the way `AlertEvent` gets one. Extending `crate::alerts::AlertKind` with
//! a `Maintenance` variant was considered (and is exactly what this task's
//! design brief flags as the fallback if nothing else fits) — but that kind
//! is keyed on `ChannelId` + sample-time + hysteresis, none of which apply
//! to a mic-asset-keyed, show-level advisory, and wiring it through would
//! mean touching `mictrace-proto`/`wire.rs`/network sync, well beyond this
//! task's data-model-plus-drift-detection scope. Instead, [`MaintenanceAdvisory`]
//! is its own small, pure value type: `mic`, a reason, and a rendered
//! message, in spec's own worked-example style ("Mic asset H-14: HF ratio
//! down 15% over last 4 shows"). Actually surfacing it in the alerts panel /
//! Notebook (spec/04 §4.3) is left to the host — M5.8 builds the mic-asset
//! chip/history UI that is the natural home for this, and Notebook itself
//! doesn't exist until M5.11 (see `crate::marked_events`'s identical
//! placeholder-until-M5.11 note on `NotebookEntryId`).
//!
//! ## Mid-show mic swap (spec/04 §4.7)
//!
//! "Swapping a mic mid-show is a one-field edit (and auto-notes it)." The
//! one-field edit itself is exactly that — assigning
//! `crate::project::ChannelEntry::mic_link` — nothing beyond a plain field
//! write is needed on the data-model side. The auto-note half needs a
//! `Notebook` entity (M5.11, not landed); [`mic_swap_note_text`] is the
//! documented hook a future Notebook integration calls to get the note's
//! text, without writing it anywhere yet.

use serde::{Deserialize, Serialize};

/// Physical mic asset identity (spec/04 §4.7). Previously a placeholder
/// `u32` alias living in `crate::marked_events` pending this module;
/// `crate::marked_events` now re-exports this definition instead of
/// defining its own.
pub type MicAssetId = u32;

// --- Calendar date -----------------------------------------------------

/// Calendar date used by [`ShowFingerprint::date`] and the marked-incident
/// window rule ("3 within 14 days") — days since the Unix epoch
/// (1970-01-01 = day 0), proleptic Gregorian. `mictrace-core` has no
/// date/time dependency today; a plain year/month-table walk (below) gives
/// exact days-since-epoch <-> (y, m, d) conversion for the ordinary
/// 1970-onward range every show date in this app will ever fall in, without
/// adding `chrono`/`time` for a single field. Not a general-purpose
/// calendar library — negative-year (BC) dates are untested and not a case
/// this app produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Date(pub i32);

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

impl Date {
    /// `month`/`day` are 1-indexed (January = 1, first of the month = 1),
    /// the ordinary calendar convention.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Self {
        let mut days: i64 = 0;
        if year >= 1970 {
            for y in 1970..year {
                days += i64::from(is_leap_year(y)) * 366 + i64::from(!is_leap_year(y)) * 365;
            }
        } else {
            for y in year..1970 {
                days -= i64::from(is_leap_year(y)) * 366 + i64::from(!is_leap_year(y)) * 365;
            }
        }
        for m in 1..month {
            days += i64::from(days_in_month(year, m));
        }
        days += i64::from(day) - 1;
        Date(days as i32)
    }

    /// Inverse of [`Date::from_ymd`].
    pub fn to_ymd(self) -> (i32, u32, u32) {
        let mut days = i64::from(self.0);
        let mut year = 1970i32;
        loop {
            let year_len: i64 = if is_leap_year(year) { 366 } else { 365 };
            if days >= year_len {
                days -= year_len;
                year += 1;
            } else if days < 0 {
                year -= 1;
                days += if is_leap_year(year) { 366 } else { 365 };
            } else {
                break;
            }
        }
        let mut month = 1u32;
        loop {
            let month_len = i64::from(days_in_month(year, month));
            if days >= month_len {
                days -= month_len;
                month += 1;
            } else {
                break;
            }
        }
        (year, month, (days + 1) as u32)
    }

    /// `self - other`, in whole days (may be negative).
    pub fn days_since(self, other: Date) -> i32 {
        self.0 - other.0
    }

    pub fn add_days(self, n: i32) -> Date {
        Date(self.0 + n)
    }

    /// Today's calendar date from the system clock, in this struct's own
    /// days-since-epoch representation -- the "what day is it" resolution
    /// the host needs to date-stamp a fresh `ShowFingerprint` (spec/04 §4.7:
    /// "one entry per show") or a `MarkedEvent` that only carries a
    /// session-relative sample time, not a calendar date (this module's own
    /// doc comment on the marked-incident rule). Pulled out of what was
    /// previously duplicated inline in `mictrace-desktop`'s
    /// `finalize_mic_fingerprints` so the mic-asset history view (spec/05
    /// §5.3, M5.8) can resolve the identical "today" for its own
    /// marked-incident advisory check without a second copy of this exact
    /// computation. Falls back to epoch day 0 if the system clock somehow
    /// reports a time before 1970 (`duration_since` erroring) rather than
    /// panicking -- this is a UI-facing date label, not a security-sensitive
    /// one, so an implausible fallback beats a crash.
    pub fn today() -> Self {
        Date(
            (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                / 86_400) as i32,
        )
    }
}

// --- MicAsset / ShowFingerprint (spec/04 §4.7, field-for-field) --------

/// spec/04 §4.7.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowFingerprint {
    pub date: Date,
    /// Long-averaged 2-band ratio during qualified audio
    /// (`mictrace_engine::fd::FdFeatures::hf_ratio`, spec/02 §2.5's "2-band
    /// split").
    pub spectral_tilt: f32,
    /// spec/08 §8.4 lists this as its own stat ("`hf_ratio` during speech")
    /// distinct from `spectral_tilt`'s "long-averaged" framing; this crate
    /// has only the one 2-band-ratio engine feature
    /// (`mictrace_engine::fd::FdFeatures::hf_ratio`) to source either from,
    /// so [`FingerprintAccumulator`] computes both as the same
    /// qualified-audio-weighted mean — a documented simplification, not a
    /// second independent measurement. Kept as its own persisted field
    /// (rather than deduplicated) so a future host that adds real
    /// speech-level detection can start populating it independently without
    /// a data-model change.
    pub hf_ratio: f32,
    /// RMS during carrier-present silence (spec/04 §4.7) — a *different*
    /// gate than `spectral_tilt`/`hf_ratio`/`clicks_per_hour`'s "qualified
    /// audio" (see [`FingerprintAccumulator::push`]'s doc comment).
    pub noise_floor_dbfs: f32,
    /// vs. the cast median that show — never computed by
    /// [`FingerprintAccumulator`] itself; see [`finalize_show_fingerprints`].
    pub rel_sensitivity_db: f32,
    pub clicks_per_hour: f32,
    pub qualified_secs: u32,
}

/// spec/04 §4.7: "one entry per show, rolling window" — a free constant
/// capping per-asset show history so a mic used for years doesn't grow its
/// persisted JSON unboundedly. Drift detection only ever looks at recent
/// shows anyway. Pending calibration, same free-constant precedent as
/// `crate::alerts`'s hysteresis margins.
pub const MAX_FINGERPRINT_HISTORY: usize = 20;

/// spec/04 §4.7.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MicAsset {
    pub id: MicAssetId,
    /// "H-14", asset tag, serial — whatever the shop uses.
    pub label: String,
    /// Free text: "DPA 4061", "TA4F lav", ...
    pub kind: String,
    #[serde(default)]
    pub notes: Vec<crate::marked_events::NotebookEntryId>,
    /// One entry per show, oldest first, capped to [`MAX_FINGERPRINT_HISTORY`]
    /// by [`MicAsset::push_fingerprint`].
    #[serde(default)]
    pub fingerprint: Vec<ShowFingerprint>,
}

impl MicAsset {
    pub fn new(id: MicAssetId, label: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            id,
            label: label.into(),
            kind: kind.into(),
            notes: Vec::new(),
            fingerprint: Vec::new(),
        }
    }

    /// Appends one show's fingerprint, trimming the oldest entries beyond
    /// [`MAX_FINGERPRINT_HISTORY`] (spec/04 §4.7's "rolling window").
    pub fn push_fingerprint(&mut self, fp: ShowFingerprint) {
        self.fingerprint.push(fp);
        if self.fingerprint.len() > MAX_FINGERPRINT_HISTORY {
            let excess = self.fingerprint.len() - MAX_FINGERPRINT_HISTORY;
            self.fingerprint.drain(0..excess);
        }
    }
}

/// spec/04 §4.1's `Project ├─ MicInventory`: "physical mic assets + health
/// fingerprints".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MicInventory {
    pub assets: Vec<MicAsset>,
}

impl MicInventory {
    pub fn get(&self, id: MicAssetId) -> Option<&MicAsset> {
        self.assets.iter().find(|a| a.id == id)
    }

    pub fn get_mut(&mut self, id: MicAssetId) -> Option<&mut MicAsset> {
        self.assets.iter_mut().find(|a| a.id == id)
    }

    /// One past the highest existing id, or `0` for an empty inventory —
    /// same "insertion order id" convention `crate::alerts::AlertEngine`
    /// uses for `AlertEvent::id`, adapted since assets aren't append-only
    /// history (one could in principle be removed) so max+1 is computed
    /// fresh rather than tracked as a counter.
    pub fn next_id(&self) -> MicAssetId {
        self.assets.iter().map(|a| a.id).max().map_or(0, |m| m + 1)
    }

    /// Creates and appends a new asset, returning its freshly assigned id.
    pub fn add(&mut self, label: impl Into<String>, kind: impl Into<String>) -> MicAssetId {
        let id = self.next_id();
        self.assets.push(MicAsset::new(id, label, kind));
        id
    }
}

// --- Qualified-audio accumulation (spec/04 §4.7, spec/08 §8.4) --------

/// One evaluation cycle's already-available signals for one mic-linked
/// channel, fed to [`FingerprintAccumulator::push`]. `hf_ratio`/`click_rate`
/// are `Option` because raw per-tick `mictrace_engine::fd::FdFeatures`
/// aren't surfaced to any host loop in this codebase yet as of this task
/// (only the fused 0-100 `FdScore` is, via
/// `mictrace_server::engine_thread::LatestFd`) — `None` simply means "no
/// reading available this tick", and those two stats' contributions are
/// skipped for that tick without discarding the tick's contribution to
/// `noise_floor_dbfs`/`qualified_secs` (see `push`'s doc comment). A future
/// task that plumbs `FdFeatures` through to the host can start passing
/// `Some` values with no signature change here.
#[derive(Debug, Clone, Copy)]
pub struct FingerprintTick {
    /// This tick's meter RMS, dBFS (`mictrace_engine::meters::MeterFrame::rms_db`).
    pub rms_dbfs: f32,
    /// Receiver carrier present this tick (spec/04 §4.5's `TelemetrySample::carrier`).
    pub carrier: bool,
    /// Whether an `AlertKind::Fd` alert is currently `Active` on this channel
    /// (spec/04 §4.3) — the "no active FD event" qualified-audio clause.
    pub active_fd_event: bool,
    /// `mictrace_engine::fd::FdFeatures::hf_ratio`, if available this tick.
    pub hf_ratio: Option<f32>,
    /// `mictrace_engine::fd::FdFeatures::click_rate` (outliers/sec), if
    /// available this tick.
    pub click_rate: Option<f32>,
    /// Elapsed seconds since the previous tick fed to this accumulator —
    /// same "measured, not assumed" convention as
    /// `crate::alerts::ChannelReading::dt_s`.
    pub dt_s: f32,
}

/// Per-channel accumulator for one mic-linked channel's fingerprint stats
/// over one show, gated to qualified audio (spec/04 §4.7, spec/08 §8.4).
/// Not itself persisted — [`FingerprintAccumulator::finalize`] produces a
/// [`RawFingerprint`] the host stores or feeds to
/// [`finalize_show_fingerprints`] at "show end / project save".
#[derive(Debug, Clone, Copy)]
pub struct FingerprintAccumulator {
    /// The "RMS above the noise floor" gate threshold, dBFS — supplied by
    /// the host (e.g. the existing `AlertThresholds::silence_dbfs`, or a
    /// per-channel calibrated value); this module doesn't invent its own
    /// number for it.
    noise_floor_gate_dbfs: f32,
    qualified_secs: f64,
    hf_weight_secs: f64,
    hf_sum: f64,
    click_total: f64,
    level_weight_secs: f64,
    level_sum: f64,
    silence_secs: f64,
    silence_level_sum: f64,
}

/// A finalized-but-not-yet-cast-normalized fingerprint for one channel/show
/// — everything [`ShowFingerprint`] has except `rel_sensitivity_db`, plus
/// the raw absolute level [`finalize_show_fingerprints`] needs to compute
/// it. Not persisted itself.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawFingerprint {
    pub date: Date,
    pub spectral_tilt: f32,
    pub hf_ratio: f32,
    pub noise_floor_dbfs: f32,
    pub clicks_per_hour: f32,
    pub qualified_secs: u32,
    /// Mean RMS dBFS during qualified audio — the absolute-level proxy
    /// [`finalize_show_fingerprints`] normalizes against the cast median.
    /// Deliberately *not* a [`ShowFingerprint`] field: spec/08 §8.4 is
    /// explicit that "absolute level is meaningless".
    pub raw_level_dbfs: f32,
}

impl FingerprintAccumulator {
    pub fn new(noise_floor_gate_dbfs: f32) -> Self {
        Self {
            noise_floor_gate_dbfs,
            qualified_secs: 0.0,
            hf_weight_secs: 0.0,
            hf_sum: 0.0,
            click_total: 0.0,
            level_weight_secs: 0.0,
            level_sum: 0.0,
            silence_secs: 0.0,
            silence_level_sum: 0.0,
        }
    }

    /// Feeds one tick. Two disjoint gates, matching spec/04 §4.7's two
    /// distinct definitions:
    ///
    /// - **Qualified audio** ("RMS above the noise floor, carrier present,
    ///   no active FD event") accrues `spectral_tilt`/`hf_ratio` (when a
    ///   reading is available this tick), `clicks_per_hour`'s running total,
    ///   the raw-level proxy, and `qualified_secs` itself.
    /// - **Carrier-present silence** (carrier present, RMS at/below the
    ///   gate — spec's own distinct definition for `noise_floor_dbfs`,
    ///   which is *not* gated on "no active FD event": a receiver reporting
    ///   silence is a silence measurement regardless of what an unrelated
    ///   FD detector's hysteresis happens to be doing) accrues
    ///   `noise_floor_dbfs`'s running mean.
    ///
    /// No carrier at all contributes to neither — "so silence and faults
    /// don't pollute baselines" (spec/08 §8.4) extends naturally to carrier
    /// loss, which is its own fault mode.
    pub fn push(&mut self, tick: &FingerprintTick) {
        let dt = f64::from(tick.dt_s.max(0.0));
        if dt <= 0.0 {
            return;
        }
        let qualified =
            tick.carrier && !tick.active_fd_event && tick.rms_dbfs > self.noise_floor_gate_dbfs;
        if qualified {
            self.qualified_secs += dt;
            self.level_sum += f64::from(tick.rms_dbfs) * dt;
            self.level_weight_secs += dt;
            if let Some(hf) = tick.hf_ratio {
                self.hf_sum += f64::from(hf) * dt;
                self.hf_weight_secs += dt;
            }
            if let Some(click_rate) = tick.click_rate {
                self.click_total += f64::from(click_rate) * dt;
            }
        } else if tick.carrier && tick.rms_dbfs <= self.noise_floor_gate_dbfs {
            self.silence_secs += dt;
            self.silence_level_sum += f64::from(tick.rms_dbfs) * dt;
        }
    }

    /// Finalizes this channel's accumulated stats for the show ("show end /
    /// project save", spec/04 §4.7). `None` when zero qualified audio
    /// accrued — a mic with no qualified audio contributes no fingerprint
    /// entry at all, extending spec's "unlinked channels simply accrue no
    /// fingerprint" to "channels that accrued nothing usable this show
    /// either".
    pub fn finalize(&self, date: Date) -> Option<RawFingerprint> {
        if self.qualified_secs <= 0.0 {
            return None;
        }
        let spectral_tilt = if self.hf_weight_secs > 0.0 {
            (self.hf_sum / self.hf_weight_secs) as f32
        } else {
            0.0
        };
        let noise_floor_dbfs = if self.silence_secs > 0.0 {
            (self.silence_level_sum / self.silence_secs) as f32
        } else {
            0.0
        };
        let clicks_per_hour = (self.click_total / (self.qualified_secs / 3600.0)) as f32;
        let raw_level_dbfs = if self.level_weight_secs > 0.0 {
            (self.level_sum / self.level_weight_secs) as f32
        } else {
            0.0
        };
        Some(RawFingerprint {
            date,
            spectral_tilt,
            hf_ratio: spectral_tilt,
            noise_floor_dbfs,
            clicks_per_hour,
            qualified_secs: self.qualified_secs.round() as u32,
            raw_level_dbfs,
        })
    }
}

fn median_of_sorted(sorted: &[f32]) -> f32 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

/// spec/04 §4.7 / spec/08 §8.4's cast-median sensitivity normalization: takes
/// every mic-linked channel's [`RawFingerprint`] for *one show* together and
/// produces each one's persisted [`ShowFingerprint`], with
/// `rel_sensitivity_db` computed against the median `raw_level_dbfs` across
/// all of them. See this module's doc comment for why a uniform cast-wide
/// gain shift cancels out here.
pub fn finalize_show_fingerprints(
    raws: &[(MicAssetId, RawFingerprint)],
) -> Vec<(MicAssetId, ShowFingerprint)> {
    if raws.is_empty() {
        return Vec::new();
    }
    let mut levels: Vec<f32> = raws.iter().map(|(_, r)| r.raw_level_dbfs).collect();
    levels.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = median_of_sorted(&levels);
    raws.iter()
        .map(|(id, r)| {
            (
                *id,
                ShowFingerprint {
                    date: r.date,
                    spectral_tilt: r.spectral_tilt,
                    hf_ratio: r.hf_ratio,
                    noise_floor_dbfs: r.noise_floor_dbfs,
                    rel_sensitivity_db: r.raw_level_dbfs - median,
                    clicks_per_hour: r.clicks_per_hour,
                    qualified_secs: r.qualified_secs,
                },
            )
        })
        .collect()
}

// --- Drift detection: EWMA baseline + one-sided CUSUM (spec/08 §8.4) --

/// Which [`ShowFingerprint`] stat a [`DriftFinding`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FingerprintStat {
    SpectralTilt,
    HfRatio,
    NoiseFloor,
    RelSensitivity,
    ClicksPerHour,
}

impl FingerprintStat {
    pub const ALL: [FingerprintStat; 5] = [
        FingerprintStat::SpectralTilt,
        FingerprintStat::HfRatio,
        FingerprintStat::NoiseFloor,
        FingerprintStat::RelSensitivity,
        FingerprintStat::ClicksPerHour,
    ];

    /// The stat's value out of one `ShowFingerprint` -- `pub` (not just
    /// crate-private) so `mictrace-desktop`'s mic-asset history view (spec/05
    /// §5.3, M5.8) can build a per-stat trend series straight from
    /// `MicAsset::fingerprint` without duplicating this match.
    pub fn pick(self, fp: &ShowFingerprint) -> f32 {
        match self {
            FingerprintStat::SpectralTilt => fp.spectral_tilt,
            FingerprintStat::HfRatio => fp.hf_ratio,
            FingerprintStat::NoiseFloor => fp.noise_floor_dbfs,
            FingerprintStat::RelSensitivity => fp.rel_sensitivity_db,
            FingerprintStat::ClicksPerHour => fp.clicks_per_hour,
        }
    }

    /// Human label for advisory messages, spec/08 §8.4's own example style
    /// ("HF ratio down 15%").
    pub fn label(self) -> &'static str {
        match self {
            FingerprintStat::SpectralTilt => "spectral tilt",
            FingerprintStat::HfRatio => "HF ratio",
            FingerprintStat::NoiseFloor => "noise floor",
            FingerprintStat::RelSensitivity => "sensitivity",
            FingerprintStat::ClicksPerHour => "clicks/hour",
        }
    }

    fn params(self) -> DriftParams {
        match self {
            // Ratio-valued (0..1-ish); a decline is the aging/moisture
            // signature (spec/08 §8.1: "gradual high-frequency sensitivity
            // decline").
            FingerprintStat::SpectralTilt => DriftParams {
                slack: 0.01,
                threshold: 0.06,
                direction: Direction::LowerIsWorse,
            },
            FingerprintStat::HfRatio => DriftParams {
                slack: 0.01,
                threshold: 0.06,
                direction: Direction::LowerIsWorse,
            },
            // dBFS; rising toward 0 dBFS (louder self-noise) is worse.
            FingerprintStat::NoiseFloor => DriftParams {
                slack: 1.0,
                threshold: 6.0,
                direction: Direction::HigherIsWorse,
            },
            // dB relative to cast median; falling behind the cast is worse.
            FingerprintStat::RelSensitivity => DriftParams {
                slack: 0.5,
                threshold: 4.0,
                direction: Direction::LowerIsWorse,
            },
            // Count/hour; rising is worse (more clicks).
            FingerprintStat::ClicksPerHour => DriftParams {
                slack: 2.0,
                threshold: 15.0,
                direction: Direction::HigherIsWorse,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    HigherIsWorse,
    LowerIsWorse,
}

#[derive(Debug, Clone, Copy)]
struct DriftParams {
    /// CUSUM slack (`k`): how much per-show change is tolerated as normal
    /// noise before it starts accumulating toward the alarm.
    slack: f32,
    /// CUSUM decision threshold (`H`): cumulative one-sided deviation past
    /// this raises the finding.
    threshold: f32,
    direction: Direction,
}

/// EWMA smoothing factor for the lagging baseline every stat's CUSUM
/// compares against. Free constant, pending calibration (spec/08 §8.8).
const EWMA_ALPHA: f32 = 0.3;

/// Minimum shows of history before drift is even evaluated — with fewer
/// there's no trend to distinguish from a single noisy sample. Free
/// constant; chosen to match the marked-incident rule's own default count
/// (spec/04 §4.7's "3 within 14 days") for consistency, not derived from it.
pub const MIN_SHOWS_FOR_DRIFT: usize = 3;

/// One stat's drift finding: the value the series started at, the value it
/// ended at, and how many shows the finding spans.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftFinding {
    pub stat: FingerprintStat,
    pub baseline: f32,
    pub latest: f32,
    pub shows: usize,
}

/// One-sided EWMA+CUSUM: `values` in show order (oldest first). Returns
/// `(first_value, last_value)` once cumulative one-sided deviation from the
/// lagging EWMA baseline crosses `params.threshold` at any point in the
/// series, `None` otherwise (including when there isn't enough history —
/// [`MIN_SHOWS_FOR_DRIFT`]).
fn cusum_ewma_drift(values: &[f32], params: DriftParams) -> Option<(f32, f32)> {
    if values.len() < MIN_SHOWS_FOR_DRIFT {
        return None;
    }
    let mut baseline = values[0];
    let mut cusum = 0.0f32;
    let mut worst = 0.0f32;
    for &v in &values[1..] {
        let residual = match params.direction {
            Direction::HigherIsWorse => v - baseline - params.slack,
            Direction::LowerIsWorse => baseline - v - params.slack,
        };
        cusum = (cusum + residual).max(0.0);
        worst = worst.max(cusum);
        baseline = EWMA_ALPHA * v + (1.0 - EWMA_ALPHA) * baseline;
    }
    if worst >= params.threshold {
        Some((values[0], values[values.len() - 1]))
    } else {
        None
    }
}

/// Runs [`cusum_ewma_drift`] over every [`FingerprintStat`] against one
/// mic's show history (spec/08 §8.4: "EWMA baseline per stat + CUSUM change
/// detection across shows"), oldest-first (matching
/// [`MicAsset::fingerprint`]'s own storage order).
pub fn detect_fingerprint_drift(history: &[ShowFingerprint]) -> Vec<DriftFinding> {
    FingerprintStat::ALL
        .into_iter()
        .filter_map(|stat| {
            let values: Vec<f32> = history.iter().map(|fp| stat.pick(fp)).collect();
            cusum_ewma_drift(&values, stat.params()).map(|(baseline, latest)| DriftFinding {
                stat,
                baseline,
                latest,
                shows: values.len(),
            })
        })
        .collect()
}

// --- Marked-incident count rule (spec/04 §4.7, spec/08 §8.4) ----------

/// spec/04 §4.7: "default 3 within 14 days, configurable".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncidentRule {
    pub window_days: u32,
    pub threshold: usize,
}

impl Default for IncidentRule {
    fn default() -> Self {
        Self {
            window_days: 14,
            threshold: 3,
        }
    }
}

/// True if any `rule.threshold` marks among `dates` (each already resolved
/// to the calendar day its mark happened on, one per qualifying
/// `MarkedEvent` for this asset — see this module's doc comment) fall
/// within a `rule.window_days`-day span, inclusive of both endpoints (so a
/// 3rd incident landing *exactly* `window_days` after the first still
/// counts). A classic sliding window over sorted dates: for every group of
/// `threshold` consecutive dates, the span between its first and last is
/// the tightest window containing that group — if that span already fits,
/// no need to check any wider or offset window.
pub fn marked_incident_advisory(dates: &[Date], rule: IncidentRule) -> bool {
    if rule.threshold == 0 || dates.len() < rule.threshold {
        return false;
    }
    let mut sorted = dates.to_vec();
    sorted.sort();
    for start in 0..=(sorted.len() - rule.threshold) {
        let end = start + rule.threshold - 1;
        if sorted[end].days_since(sorted[start]) <= rule.window_days as i32 {
            return true;
        }
    }
    false
}

// --- Maintenance advisories (see this module's top doc comment) -------

#[derive(Debug, Clone, PartialEq)]
pub enum AdvisoryReason {
    FingerprintDrift(DriftFinding),
    MarkedIncidents { count: usize, window_days: u32 },
}

/// spec/04 §4.3 / §4.7's "maintenance advisory" — see this module's top doc
/// comment for why this is its own type rather than an `AlertKind` variant.
#[derive(Debug, Clone, PartialEq)]
pub struct MaintenanceAdvisory {
    pub mic: MicAssetId,
    pub reason: AdvisoryReason,
    pub message: String,
}

fn drift_message(label_prefix: &str, finding: &DriftFinding) -> String {
    let pct = if finding.baseline != 0.0 {
        ((finding.latest - finding.baseline) / finding.baseline.abs() * 100.0).abs()
    } else {
        0.0
    };
    let direction = if finding.latest < finding.baseline {
        "down"
    } else {
        "up"
    };
    format!(
        "Mic asset {}: {} {direction} {pct:.0}% over last {} shows",
        label_prefix,
        finding.stat.label(),
        finding.shows,
    )
}

/// Evaluates both drift (over `asset.fingerprint`) and the marked-incident
/// rule (over `marked_dates`, already resolved by the caller — see this
/// module's doc comment) for one asset, at "show end / project save" (spec/04
/// §4.7). Call once per asset per finalize/save.
pub fn evaluate_maintenance_advisories(
    asset: &MicAsset,
    marked_dates: &[Date],
    rule: IncidentRule,
) -> Vec<MaintenanceAdvisory> {
    let mut out = Vec::new();
    for finding in detect_fingerprint_drift(&asset.fingerprint) {
        let message = drift_message(&asset.label, &finding);
        out.push(MaintenanceAdvisory {
            mic: asset.id,
            reason: AdvisoryReason::FingerprintDrift(finding),
            message,
        });
    }
    if marked_incident_advisory(marked_dates, rule) {
        out.push(MaintenanceAdvisory {
            mic: asset.id,
            reason: AdvisoryReason::MarkedIncidents {
                count: marked_dates.len(),
                window_days: rule.window_days,
            },
            message: format!(
                "Mic asset {}: {} marked incidents within {} days",
                asset.label, rule.threshold, rule.window_days
            ),
        });
    }
    out
}

// --- Mid-show mic swap auto-note hook (spec/04 §4.7) -------------------

/// The note text a future Notebook integration (M5.11) would record for a
/// `mic_link` edit — see this module's doc comment. Does not write
/// anywhere; purely a text-rendering hook.
pub fn mic_swap_note_text(
    channel_name: &str,
    old: Option<&MicAsset>,
    new: Option<&MicAsset>,
) -> String {
    match (old, new) {
        (Some(o), Some(n)) if o.id == n.id => {
            format!("{channel_name}: mic link unchanged ({})", n.label)
        }
        (Some(o), Some(n)) => format!(
            "{channel_name}: mic swapped from {} to {}",
            o.label, n.label
        ),
        (None, Some(n)) => format!("{channel_name}: mic linked to {}", n.label),
        (Some(o), None) => format!("{channel_name}: mic unlinked (was {})", o.label),
        (None, None) => format!("{channel_name}: mic link unchanged (none)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(date: Date, spectral_tilt: f32, hf_ratio: f32, noise_floor_dbfs: f32) -> ShowFingerprint {
        ShowFingerprint {
            date,
            spectral_tilt,
            hf_ratio,
            noise_floor_dbfs,
            rel_sensitivity_db: 0.0,
            clicks_per_hour: 0.0,
            qualified_secs: 3600,
        }
    }

    // --- Date ---

    #[test]
    fn date_epoch_is_day_zero() {
        assert_eq!(Date::from_ymd(1970, 1, 1), Date(0));
    }

    #[test]
    fn date_round_trips_ymd() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2000, 2, 29), // leap day
            (2024, 12, 31),
            (2026, 7, 23),
            (1969, 12, 31), // pre-epoch
            (1960, 6, 15),
        ] {
            let date = Date::from_ymd(y, m, d);
            assert_eq!(date.to_ymd(), (y, m, d), "round trip for {y}-{m}-{d}");
        }
    }

    #[test]
    fn date_days_since_matches_known_span() {
        // 2024 is a leap year: Jan 1 -> Mar 1 is 31 + 29 = 60 days.
        let jan1 = Date::from_ymd(2024, 1, 1);
        let mar1 = Date::from_ymd(2024, 3, 1);
        assert_eq!(mar1.days_since(jan1), 60);
        assert_eq!(jan1.days_since(mar1), -60);
    }

    #[test]
    fn date_add_days_matches_days_since() {
        let d = Date::from_ymd(2026, 1, 1);
        assert_eq!(d.add_days(14).days_since(d), 14);
    }

    /// Not a fixed-value test (the system clock isn't deterministic) --
    /// just pins that it lands somewhere plausible (this repo did not exist
    /// before 2026) rather than the epoch-day-0 fallback firing on an
    /// ordinary, correctly-clocked machine.
    #[test]
    fn today_lands_after_this_repo_existed() {
        let (year, _, _) = Date::today().to_ymd();
        assert!(
            year >= 2026,
            "Date::today() reported an implausible year {year}"
        );
    }

    // --- MicInventory ---

    #[test]
    fn mic_inventory_add_assigns_increasing_ids() {
        let mut inventory = MicInventory::default();
        let a = inventory.add("H-14", "DPA 4061");
        let b = inventory.add("H-15", "DPA 4061");
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        assert_eq!(inventory.get(a).unwrap().label, "H-14");
        assert_eq!(inventory.get(b).unwrap().label, "H-15");
        assert!(inventory.get(99).is_none());
    }

    #[test]
    fn push_fingerprint_caps_rolling_window() {
        let mut asset = MicAsset::new(0, "H-14", "DPA 4061");
        for i in 0..(MAX_FINGERPRINT_HISTORY + 5) {
            asset.push_fingerprint(fp(Date(i as i32), 0.3, 0.3, -60.0));
        }
        assert_eq!(asset.fingerprint.len(), MAX_FINGERPRINT_HISTORY);
        // Oldest entries were trimmed -- the newest 20 remain.
        assert_eq!(asset.fingerprint[0].date, Date(5));
        assert_eq!(
            asset.fingerprint.last().unwrap().date,
            Date((MAX_FINGERPRINT_HISTORY + 4) as i32)
        );
    }

    // --- Qualified-audio gate ---

    fn tick(rms_dbfs: f32, carrier: bool, active_fd_event: bool, dt_s: f32) -> FingerprintTick {
        FingerprintTick {
            rms_dbfs,
            carrier,
            active_fd_event,
            hf_ratio: Some(0.3),
            click_rate: Some(0.0),
            dt_s,
        }
    }

    #[test]
    fn silence_accrues_nothing_to_qualified_stats() {
        let mut acc = FingerprintAccumulator::new(-60.0);
        for _ in 0..100 {
            acc.push(&tick(-70.0, true, false, 1.0));
        }
        // Silence lands in noise-floor tracking, not qualified audio.
        assert_eq!(acc.finalize(Date(0)), None);
    }

    #[test]
    fn carrier_loss_accrues_nothing_at_all() {
        let mut acc = FingerprintAccumulator::new(-60.0);
        for _ in 0..100 {
            // RMS well above the gate, but no carrier -- must not qualify,
            // and must not count as "silence" either (that needs carrier
            // present too).
            acc.push(&tick(-20.0, false, false, 1.0));
        }
        assert_eq!(acc.finalize(Date(0)), None);
    }

    #[test]
    fn active_fd_event_accrues_nothing_to_qualified_stats() {
        let mut acc = FingerprintAccumulator::new(-60.0);
        for _ in 0..100 {
            // Loud enough and carrier present, but an FD event is active.
            acc.push(&tick(-20.0, true, true, 1.0));
        }
        assert_eq!(acc.finalize(Date(0)), None);
    }

    #[test]
    fn qualified_audio_accumulates_and_finalizes() {
        let mut acc = FingerprintAccumulator::new(-60.0);
        for _ in 0..3600 {
            acc.push(&FingerprintTick {
                rms_dbfs: -20.0,
                carrier: true,
                active_fd_event: false,
                hf_ratio: Some(0.35),
                click_rate: Some(1.0),
                dt_s: 1.0,
            });
        }
        let raw = acc.finalize(Date(0)).expect("qualified audio accrued");
        assert_eq!(raw.qualified_secs, 3600);
        assert!((raw.spectral_tilt - 0.35).abs() < 1e-4);
        assert!((raw.hf_ratio - 0.35).abs() < 1e-4);
        assert!((raw.clicks_per_hour - 3600.0).abs() < 1.0); // 1 click/s * 3600s / 1hr
        assert!((raw.raw_level_dbfs - (-20.0)).abs() < 1e-3);
    }

    #[test]
    fn silence_and_qualified_periods_each_feed_their_own_stat() {
        let mut acc = FingerprintAccumulator::new(-60.0);
        for _ in 0..1800 {
            acc.push(&tick(-70.0, true, false, 1.0)); // silence
        }
        for _ in 0..1800 {
            acc.push(&FingerprintTick {
                rms_dbfs: -20.0,
                carrier: true,
                active_fd_event: false,
                hf_ratio: Some(0.3),
                click_rate: Some(0.0),
                dt_s: 1.0,
            });
        }
        let raw = acc.finalize(Date(0)).expect("some qualified audio accrued");
        assert_eq!(raw.qualified_secs, 1800);
        assert!((raw.noise_floor_dbfs - (-70.0)).abs() < 1e-3);
    }

    #[test]
    fn missing_hf_and_click_readings_still_count_qualified_secs() {
        let mut acc = FingerprintAccumulator::new(-60.0);
        for _ in 0..10 {
            acc.push(&FingerprintTick {
                rms_dbfs: -20.0,
                carrier: true,
                active_fd_event: false,
                hf_ratio: None,
                click_rate: None,
                dt_s: 1.0,
            });
        }
        let raw = acc.finalize(Date(0)).expect("qualified audio accrued");
        assert_eq!(raw.qualified_secs, 10);
        assert_eq!(raw.spectral_tilt, 0.0);
        assert_eq!(raw.clicks_per_hour, 0.0);
    }

    // --- Cast-median normalization ---

    #[test]
    fn cast_median_normalizes_relative_sensitivity() {
        let raws = vec![
            (
                1,
                RawFingerprint {
                    date: Date(0),
                    spectral_tilt: 0.3,
                    hf_ratio: 0.3,
                    noise_floor_dbfs: -65.0,
                    clicks_per_hour: 0.0,
                    qualified_secs: 3600,
                    raw_level_dbfs: -20.0,
                },
            ),
            (
                2,
                RawFingerprint {
                    date: Date(0),
                    spectral_tilt: 0.3,
                    hf_ratio: 0.3,
                    noise_floor_dbfs: -65.0,
                    clicks_per_hour: 0.0,
                    qualified_secs: 3600,
                    raw_level_dbfs: -18.0,
                },
            ),
            (
                3,
                RawFingerprint {
                    date: Date(0),
                    spectral_tilt: 0.3,
                    hf_ratio: 0.3,
                    noise_floor_dbfs: -65.0,
                    clicks_per_hour: 0.0,
                    qualified_secs: 3600,
                    raw_level_dbfs: -22.0,
                },
            ),
        ];
        let finalized = finalize_show_fingerprints(&raws);
        // Median raw level is -20.0 (mic 1) -> its rel_sensitivity_db is 0.
        let mic1 = &finalized.iter().find(|(id, _)| *id == 1).unwrap().1;
        let mic2 = &finalized.iter().find(|(id, _)| *id == 2).unwrap().1;
        let mic3 = &finalized.iter().find(|(id, _)| *id == 3).unwrap().1;
        assert!((mic1.rel_sensitivity_db - 0.0).abs() < 1e-4);
        assert!((mic2.rel_sensitivity_db - 2.0).abs() < 1e-4);
        assert!((mic3.rel_sensitivity_db - (-2.0)).abs() < 1e-4);
    }

    #[test]
    fn cast_median_shift_does_not_trigger_drift() {
        // Simulate 6 shows: mic 1's level relative to the rest of the cast
        // never actually changes, but the whole cast's absolute level rides
        // up 2dB every show (a global gain-structure change -- e.g. the
        // house board gain gradually creeping up over a run). After
        // cast-median normalization, mic 1's rel_sensitivity_db must stay
        // flat, so drift detection on RelSensitivity must not fire.
        let mut history = Vec::new();
        for show in 0..6 {
            let global_shift = show as f32 * 2.0;
            let raws = vec![
                (
                    1,
                    RawFingerprint {
                        date: Date(show),
                        spectral_tilt: 0.3,
                        hf_ratio: 0.3,
                        noise_floor_dbfs: -65.0,
                        clicks_per_hour: 0.0,
                        qualified_secs: 3600,
                        raw_level_dbfs: -20.0 + global_shift,
                    },
                ),
                (
                    2,
                    RawFingerprint {
                        date: Date(show),
                        spectral_tilt: 0.3,
                        hf_ratio: 0.3,
                        noise_floor_dbfs: -65.0,
                        clicks_per_hour: 0.0,
                        qualified_secs: 3600,
                        raw_level_dbfs: -18.0 + global_shift,
                    },
                ),
                (
                    3,
                    RawFingerprint {
                        date: Date(show),
                        spectral_tilt: 0.3,
                        hf_ratio: 0.3,
                        noise_floor_dbfs: -65.0,
                        clicks_per_hour: 0.0,
                        qualified_secs: 3600,
                        raw_level_dbfs: -22.0 + global_shift,
                    },
                ),
            ];
            let finalized = finalize_show_fingerprints(&raws);
            let mic1 = finalized.into_iter().find(|(id, _)| *id == 1).unwrap().1;
            history.push(mic1);
        }
        let findings = detect_fingerprint_drift(&history);
        assert!(
            !findings
                .iter()
                .any(|f| f.stat == FingerprintStat::RelSensitivity),
            "a uniform cast-wide gain shift must not read as sensitivity drift: {findings:?}"
        );
    }

    // --- Drift detection ---

    #[test]
    fn synthetic_multi_show_hf_ratio_drift_triggers() {
        // A genuine, steady decline in hf_ratio across 6 shows -- capsule
        // aging's own signature (spec/08 §8.1: "gradual high-frequency
        // sensitivity decline").
        let values = [0.40, 0.37, 0.34, 0.30, 0.26, 0.22];
        let history: Vec<ShowFingerprint> = values
            .iter()
            .enumerate()
            .map(|(i, &v)| fp(Date(i as i32), v, v, -65.0))
            .collect();
        let findings = detect_fingerprint_drift(&history);
        let hf_finding = findings
            .iter()
            .find(|f| f.stat == FingerprintStat::HfRatio)
            .expect("steady hf_ratio decline must trigger a drift finding");
        assert!(hf_finding.latest < hf_finding.baseline);
        let tilt_finding = findings
            .iter()
            .find(|f| f.stat == FingerprintStat::SpectralTilt)
            .expect("spectral_tilt tracks the same decline");
        assert!(tilt_finding.latest < tilt_finding.baseline);
    }

    #[test]
    fn flat_noisy_history_does_not_trigger_drift() {
        // Small noise around a constant mean -- must not accumulate false
        // drift (the EWMA baseline should track it closely enough that the
        // CUSUM keeps resetting to zero).
        let values = [0.30, 0.31, 0.29, 0.305, 0.295, 0.30, 0.302, 0.298];
        let history: Vec<ShowFingerprint> = values
            .iter()
            .enumerate()
            .map(|(i, &v)| fp(Date(i as i32), v, v, -65.0))
            .collect();
        let findings = detect_fingerprint_drift(&history);
        assert!(
            findings.is_empty(),
            "flat noisy history must not trigger drift: {findings:?}"
        );
    }

    #[test]
    fn fewer_than_min_shows_never_triggers_drift() {
        let history: Vec<ShowFingerprint> = [0.40, 0.10]
            .iter()
            .enumerate()
            .map(|(i, &v)| fp(Date(i as i32), v, v, -65.0))
            .collect();
        assert!(detect_fingerprint_drift(&history).is_empty());
    }

    #[test]
    fn noise_floor_rise_triggers_higher_is_worse_direction() {
        let values = [-70.0, -68.0, -65.0, -60.0, -55.0, -50.0];
        let history: Vec<ShowFingerprint> = values
            .iter()
            .enumerate()
            .map(|(i, &v)| fp(Date(i as i32), 0.3, 0.3, v))
            .collect();
        let findings = detect_fingerprint_drift(&history);
        assert!(findings
            .iter()
            .any(|f| f.stat == FingerprintStat::NoiseFloor));
    }

    // --- Marked-incident rule ---

    #[test]
    fn two_incidents_never_trigger_the_default_rule() {
        let dates = [Date::from_ymd(2026, 1, 1), Date::from_ymd(2026, 1, 10)];
        assert!(!marked_incident_advisory(&dates, IncidentRule::default()));
    }

    #[test]
    fn three_incidents_within_window_trigger() {
        let dates = [
            Date::from_ymd(2026, 1, 1),
            Date::from_ymd(2026, 1, 8),
            Date::from_ymd(2026, 1, 13),
        ];
        assert!(marked_incident_advisory(&dates, IncidentRule::default()));
    }

    #[test]
    fn third_incident_exactly_at_day_14_boundary_triggers() {
        let start = Date::from_ymd(2026, 1, 1);
        let dates = [start, start.add_days(7), start.add_days(14)];
        assert!(
            marked_incident_advisory(&dates, IncidentRule::default()),
            "a 3rd incident exactly 14 days after the first must count (inclusive boundary)"
        );
    }

    #[test]
    fn third_incident_at_day_15_does_not_trigger() {
        let start = Date::from_ymd(2026, 1, 1);
        let dates = [start, start.add_days(7), start.add_days(15)];
        assert!(!marked_incident_advisory(&dates, IncidentRule::default()));
    }

    #[test]
    fn three_incidents_spread_wider_than_window_do_not_trigger() {
        let dates = [
            Date::from_ymd(2026, 1, 1),
            Date::from_ymd(2026, 1, 20),
            Date::from_ymd(2026, 2, 10),
        ];
        assert!(!marked_incident_advisory(&dates, IncidentRule::default()));
    }

    #[test]
    fn configurable_rule_overrides_default_window_and_threshold() {
        let dates = [Date::from_ymd(2026, 1, 1), Date::from_ymd(2026, 1, 3)];
        let rule = IncidentRule {
            window_days: 5,
            threshold: 2,
        };
        assert!(marked_incident_advisory(&dates, rule));
    }

    #[test]
    fn zero_threshold_never_triggers() {
        let dates = [Date::from_ymd(2026, 1, 1)];
        let rule = IncidentRule {
            window_days: 14,
            threshold: 0,
        };
        assert!(!marked_incident_advisory(&dates, rule));
    }

    // --- evaluate_maintenance_advisories ---

    #[test]
    fn evaluate_maintenance_advisories_combines_drift_and_incidents() {
        let mut asset = MicAsset::new(7, "H-14", "DPA 4061");
        for (i, &v) in [0.40, 0.37, 0.34, 0.30, 0.26, 0.22].iter().enumerate() {
            asset.push_fingerprint(fp(Date(i as i32), v, v, -65.0));
        }
        let start = Date::from_ymd(2026, 1, 1);
        let marked_dates = [start, start.add_days(5), start.add_days(10)];
        let advisories =
            evaluate_maintenance_advisories(&asset, &marked_dates, IncidentRule::default());
        assert!(advisories
            .iter()
            .any(|a| matches!(a.reason, AdvisoryReason::FingerprintDrift(_))));
        assert!(advisories
            .iter()
            .any(|a| matches!(a.reason, AdvisoryReason::MarkedIncidents { .. })));
        for advisory in &advisories {
            assert_eq!(advisory.mic, 7);
            assert!(advisory.message.contains("H-14"));
        }
    }

    #[test]
    fn evaluate_maintenance_advisories_empty_when_nothing_qualifies() {
        let asset = MicAsset::new(1, "H-1", "DPA 4061");
        let advisories = evaluate_maintenance_advisories(&asset, &[], IncidentRule::default());
        assert!(advisories.is_empty());
    }

    // --- mic_swap_note_text ---

    #[test]
    fn mic_swap_note_text_covers_all_transitions() {
        let a = MicAsset::new(1, "H-14", "DPA 4061");
        let b = MicAsset::new(2, "H-15", "DPA 4061");
        assert!(mic_swap_note_text("Lav 12", None, Some(&a)).contains("linked to H-14"));
        assert!(
            mic_swap_note_text("Lav 12", Some(&a), Some(&b)).contains("swapped from H-14 to H-15")
        );
        assert!(mic_swap_note_text("Lav 12", Some(&a), None).contains("unlinked"));
        assert!(mic_swap_note_text("Lav 12", None, None).contains("unchanged"));
    }

    // --- serde round trip ---

    #[test]
    fn mic_asset_serde_round_trips() {
        let mut asset = MicAsset::new(3, "H-14", "DPA 4061");
        asset.push_fingerprint(fp(Date::from_ymd(2026, 1, 1), 0.3, 0.3, -65.0));
        let json = serde_json::to_string(&asset).expect("serialize");
        let restored: MicAsset = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(asset, restored);
    }

    #[test]
    fn mic_inventory_serde_round_trips() {
        let mut inventory = MicInventory::default();
        inventory.add("H-14", "DPA 4061");
        let json = serde_json::to_string(&inventory).expect("serialize");
        let restored: MicInventory = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(inventory, restored);
    }
}
