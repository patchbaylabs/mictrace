//! Alerts panel (spec/05-desktop-ui.md §5.8, TODO M3.12): sidebar rows,
//! badge count, ack/dismiss, replay jump, per-kind sound — plus the pure
//! helpers behind the grid card's alert tint (§5.2). Pure view-model,
//! chime-synthesis, and tint logic live here so they're testable without an
//! egui context (mirrors `viewmodel.rs`'s split); `show()` is the one
//! function that actually paints, following `patch_editor.rs`/`settings.rs`'s
//! precedent of a self-contained `show(ui, ...)` for a screen with its own
//! nontrivial state.
//!
//! Scope cuts, both noted in TODO M3.12's completion entry:
//! - The alert *detail* view (rule-table diagnosis text, spec/05 §5.8's
//!   second paragraph) is still out of scope here — it needs
//!   `mictrace_core::diagnosis` fed a `FaultClass` guess, which nothing
//!   classifies automatically yet (only `MarkedEvent`, M3.10, carries one,
//!   supplied by a human at mark time). TODO M5.14's own task line lists
//!   "[Contribute…] on alerts and marks", not the diagnosis-text detail
//!   view, so `[Contribute…]` (below) is wired directly onto each row
//!   instead of behind a detail view that has nothing to classify an
//!   alert's `FaultClass` from yet.
//! - `AlertKind::Fd` fires live as of M3.15: `alert_host`'s evaluation pass
//!   joins the latest FD score snapshot into each pass's `ChannelReading::
//!   fd_score`, closing the earlier M3.5/M3.6/M3.7 "nothing feeds it a score
//!   yet" cut. Its default threshold (60) is rarely crossed with the current
//!   placeholder fusion weights, so it's an easy kind to forget is actually
//!   live — worth keeping in mind when this module's Fd-specific paths (rows,
//!   capture buttons, sound, tint) look untested in the field.

use std::collections::HashMap;
use std::time::Duration;

use mictrace_core::alerts::{
    AlertEvent, AlertKind, AlertStatus, ChannelId, LikelyCause, SampleTime, ThresholdSuggestion,
};
use mictrace_core::marked_events::{MarkedEvent, MarkedEventId};
use mictrace_core::project::ChannelEntry;
use serde::{Deserialize, Serialize};

use crate::theme;
use patchbay_ui::md3;

/// Local-operator placeholder for `Acked`/`Dismissed`'s `by` field, pending
/// M4's `ClientName` — mirrors `mictrace_core::alerts`' own documented scope
/// cut for that field (it's a plain `String` there too).
pub const LOCAL_OPERATOR: &str = "local";

/// spec/05 §5.8: "Alert sound configurable per kind (off / soft / loud)".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SoundLevel {
    Off,
    Soft,
    Loud,
}

impl SoundLevel {
    pub fn label(self) -> &'static str {
        match self {
            SoundLevel::Off => "Off",
            SoundLevel::Soft => "Soft",
            SoundLevel::Loud => "Loud",
        }
    }

    /// Cycles Off -> Soft -> Loud -> Off: one click-to-cycle control per
    /// kind rather than a 3-way radio group, so each row stays a single
    /// ≥32px hit target (booth-friendly, spec/05's "techs wear gloves").
    pub fn cycle(self) -> Self {
        match self {
            SoundLevel::Off => SoundLevel::Soft,
            SoundLevel::Soft => SoundLevel::Loud,
            SoundLevel::Loud => SoundLevel::Off,
        }
    }

    /// Chime peak amplitude. Free constants pending real-world tuning —
    /// same "placeholder, documented" precedent
    /// `mictrace_core::alerts`' hysteresis clear-margins already set.
    fn amplitude(self) -> f32 {
        match self {
            SoundLevel::Off => 0.0,
            SoundLevel::Soft => 0.12,
            SoundLevel::Loud => 0.45,
        }
    }
}

/// Per-kind alert preferences: sound level (spec/05 §5.8) plus an on/off
/// switch that disables the kind entirely (no alert, tint, badge or sound).
/// Battery/RF default to `Off` sound — they move at telemetry pace, not
/// audio-emergency pace — but can be given a chime here like any other kind.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AlertSoundSettings {
    pub peak: SoundLevel,
    /// (formerly `scp`)
    #[serde(alias = "scp")]
    pub fd: SoundLevel,
    pub silence: SoundLevel,
    #[serde(default = "default_quiet")]
    pub battery: SoundLevel,
    #[serde(default = "default_quiet")]
    pub rf: SoundLevel,
    #[serde(default = "default_quiet")]
    pub interference: SoundLevel,
    /// Bitmask of kinds this location hides outright, bit = [`kind_bit`].
    /// Zero (the default) keeps every kind enabled. A view setting (spec/04
    /// §4.3): the server still evaluates and broadcasts every kind.
    #[serde(default)]
    pub disabled_mask: u8,
    /// Seconds before an open alert of each kind reads as cleared at this
    /// location, indexed by [`kind_index`]. `0` (the default) = never; the
    /// alert clears only when its condition resolves. A view setting, like
    /// `disabled_mask`: the server's own alert state is untouched.
    #[serde(default, deserialize_with = "deserialize_auto_clear")]
    pub auto_clear_s: [u16; ALERT_KIND_COUNT],
}

/// Number of [`AlertKind`]s — the length of every per-kind array here.
pub const ALERT_KIND_COUNT: usize = 6;

fn default_quiet() -> SoundLevel {
    SoundLevel::Off
}

/// Reads `auto_clear_s` from any length, padding missing kinds with `0`
/// (never) and ignoring extras, so settings saved before a kind was added
/// still load instead of falling back to defaults wholesale.
fn deserialize_auto_clear<'de, D>(deserializer: D) -> Result<[u16; ALERT_KIND_COUNT], D::Error>
where
    D: serde::Deserializer<'de>,
{
    let stored = Vec::<u16>::deserialize(deserializer)?;
    let mut out = [0u16; ALERT_KIND_COUNT];
    for (slot, value) in out.iter_mut().zip(stored) {
        *slot = value;
    }
    Ok(out)
}

fn kind_index(kind: AlertKind) -> usize {
    match kind {
        AlertKind::Peak => 0,
        AlertKind::Fd => 1,
        AlertKind::Silence => 2,
        AlertKind::Battery => 3,
        AlertKind::LowRf => 4,
        AlertKind::Interference => 5,
    }
}

fn kind_bit(kind: AlertKind) -> u8 {
    1 << kind_index(kind)
}

impl Default for AlertSoundSettings {
    fn default() -> Self {
        // Peak defaults Loud since it's the safety-critical clip/overload
        // case; FD/Silence default to a less intrusive Soft; Battery/RF/
        // Interference stay silent as before. Arbitrary, documented placeholders — not
        // spec-mandated defaults.
        Self {
            peak: SoundLevel::Loud,
            fd: SoundLevel::Soft,
            silence: SoundLevel::Soft,
            battery: SoundLevel::Off,
            rf: SoundLevel::Off,
            interference: SoundLevel::Off,
            disabled_mask: 0,
            auto_clear_s: [0; ALERT_KIND_COUNT],
        }
    }
}

impl AlertSoundSettings {
    pub fn level_for(self, kind: AlertKind) -> SoundLevel {
        match kind {
            AlertKind::Peak => self.peak,
            AlertKind::Fd => self.fd,
            AlertKind::Silence => self.silence,
            AlertKind::Battery => self.battery,
            AlertKind::LowRf => self.rf,
            AlertKind::Interference => self.interference,
        }
    }

    pub fn set_level_for(&mut self, kind: AlertKind, level: SoundLevel) {
        match kind {
            AlertKind::Peak => self.peak = level,
            AlertKind::Fd => self.fd = level,
            AlertKind::Silence => self.silence = level,
            AlertKind::Battery => self.battery = level,
            AlertKind::LowRf => self.rf = level,
            AlertKind::Interference => self.interference = level,
        }
    }

    pub fn enabled_for(self, kind: AlertKind) -> bool {
        self.disabled_mask & kind_bit(kind) == 0
    }

    pub fn set_enabled_for(&mut self, kind: AlertKind, enabled: bool) {
        if enabled {
            self.disabled_mask &= !kind_bit(kind);
        } else {
            self.disabled_mask |= kind_bit(kind);
        }
    }

    pub fn auto_clear_for(self, kind: AlertKind) -> u16 {
        self.auto_clear_s[kind_index(kind)]
    }

    pub fn set_auto_clear_for(&mut self, kind: AlertKind, secs: u16) {
        self.auto_clear_s[kind_index(kind)] = secs;
    }

    /// Whether an alert of `kind` raised at `at` has outlived this
    /// location's auto-clear age by `now`. `false` with no age set, or
    /// with no clock (`sample_rate == 0`, e.g. a client whose server's
    /// audio is stopped).
    pub fn auto_cleared(
        self,
        kind: AlertKind,
        at: SampleTime,
        now: SampleTime,
        sample_rate: u32,
    ) -> bool {
        let secs = self.auto_clear_for(kind);
        secs > 0
            && sample_rate > 0
            && now.saturating_sub(at) >= u64::from(secs) * u64::from(sample_rate)
    }
}

/// Distinct base tone per kind so an operator can tell alerts apart by ear
/// without looking — Peak highest, Silence lowest.
fn base_frequency_hz(kind: AlertKind) -> f32 {
    match kind {
        AlertKind::Peak => 880.0,
        AlertKind::Fd => 660.0,
        AlertKind::Silence => 440.0,
        AlertKind::Battery => 550.0,
        AlertKind::LowRf => 520.0,
        AlertKind::Interference => 600.0,
    }
}

/// Plain-language description of what `kind` sounds like at `level`, shown
/// beside the Settings preview button.
pub fn chime_description(kind: AlertKind, level: SoundLevel) -> String {
    if level == SoundLevel::Off {
        return "silent".to_owned();
    }
    let shape = if kind == AlertKind::Peak {
        "double beep"
    } else {
        "single beep"
    };
    format!(
        "{} {shape}, {:.0} Hz",
        level.label().to_lowercase(),
        base_frequency_hz(kind)
    )
}

const CHIME_DURATION_S: f32 = 0.18;
/// Silence gap separating Peak's double-beep (its extra urgency) from a
/// single continuous tone.
const CHIME_GAP_S: f32 = 0.06;

fn seconds_to_samples(secs: f32, sample_rate: u32) -> usize {
    (secs * sample_rate as f32).round().max(0.0) as usize
}

/// One sine tone with a short linear fade-in/out (avoids an audible click at
/// the buffer edges — this gets spliced directly into the live output mix by
/// the engine tick thread, `PendingImpulse::take_next`).
fn tone(freq_hz: f32, duration_s: f32, amplitude: f32, sample_rate: u32) -> Vec<f32> {
    let n = seconds_to_samples(duration_s, sample_rate);
    let fade_n = (n / 8).max(1);
    (0..n)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            let envelope = if i < fade_n {
                i as f32 / fade_n as f32
            } else if i + fade_n >= n {
                (n - i) as f32 / fade_n as f32
            } else {
                1.0
            };
            amplitude * envelope * (2.0 * std::f32::consts::PI * freq_hz * t).sin()
        })
        .collect()
}

/// Synthesizes a short local chime for a newly-fired alert (spec/05 §5.8:
/// "sounds play locally on each location so the booth can be loud while the
/// mix position stays silent" — each running instance decides its own cue
/// independently). `SoundLevel::Off` (or a zero sample rate) returns an
/// empty buffer; callers should skip queuing entirely on an empty result
/// rather than queue silence, so an in-flight chime never gets cut short by
/// a same-tick `Off`-configured kind.
pub fn chime_samples(kind: AlertKind, level: SoundLevel, sample_rate: u32) -> Vec<f32> {
    let amplitude = level.amplitude();
    if amplitude <= 0.0 || sample_rate == 0 {
        return Vec::new();
    }
    let freq = base_frequency_hz(kind);
    let mut samples = tone(freq, CHIME_DURATION_S, amplitude, sample_rate);
    if kind == AlertKind::Peak {
        samples.resize(
            samples.len() + seconds_to_samples(CHIME_GAP_S, sample_rate),
            0.0,
        );
        samples.extend(tone(freq, CHIME_DURATION_S, amplitude, sample_rate));
    }
    samples
}

/// This frame's sound cues for newly-fired alerts: one `(kind, level)` per
/// fired event whose configured level isn't `Off`, in firing order. Kinds
/// configured `Off` are filtered out here so a caller can just queue
/// whatever this returns without rechecking the setting itself.
pub fn sounds_for_newly_fired<'a>(
    fired: impl Iterator<Item = &'a AlertEvent>,
    settings: AlertSoundSettings,
) -> Vec<(AlertKind, SoundLevel)> {
    fired
        .filter(|e| settings.enabled_for(e.kind))
        .map(|e| (e.kind, settings.level_for(e.kind)))
        .filter(|(_, level)| *level != SoundLevel::Off)
        .collect()
}

/// spec/05 §5.2: "peak = red flash, FD = amber, silence = blue-grey".
/// `Battery`/`LowRf`/`Interference` get "badge icons" instead (same line
/// of spec) even
/// though they're evaluated now too (TODO M5.5) — the per-channel telemetry
/// gauges `channel_card::paint_telemetry` already paint on the
/// card are that badge, so these two kinds deliberately have no card tint
/// here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertTint {
    Peak,
    Fd,
    Silence,
}

impl AlertTint {
    fn for_kind(kind: AlertKind) -> Option<Self> {
        match kind {
            AlertKind::Peak => Some(AlertTint::Peak),
            AlertKind::Fd => Some(AlertTint::Fd),
            AlertKind::Silence => Some(AlertTint::Silence),
            AlertKind::Battery | AlertKind::LowRf | AlertKind::Interference => None,
        }
    }

    /// Severity order used to pick one tint when a channel has more than one
    /// open kind at once (spec's card diagram tints "the whole card", i.e.
    /// one state, not a stack): an unresolved clip/overload is more urgent
    /// than a possible fingerprint drift, which is in turn more actionable
    /// than plain silence (could just be between cues).
    fn severity(self) -> u8 {
        match self {
            AlertTint::Peak => 2,
            AlertTint::Fd => 1,
            AlertTint::Silence => 0,
        }
    }

    /// Base RGB for this tint — plain data (no `egui::Color32` dependency),
    /// same "colors chosen by the painting code" split `viewmodel.rs`'s
    /// `ListenState` uses, kept here instead since `show()` below already
    /// needs the mapping too and duplicating it would drift. The actual
    /// values live in `theme.rs`'s `ALERT_TINT_*` constants now, pulled
    /// back out to a tuple here so this method's own API stays
    /// `Color32`-free.
    pub fn rgb(self) -> (u8, u8, u8) {
        let c = match self {
            AlertTint::Peak => theme::ALERT_TINT_PEAK,
            AlertTint::Fd => theme::ALERT_TINT_FD,
            AlertTint::Silence => theme::ALERT_TINT_SILENCE,
        };
        (c.r(), c.g(), c.b())
    }
}

/// Every channel's card tint (spec/05 §5.2), one O(open alerts) pass rather
/// than an O(channels × alerts) scan per card. spec/04 §4.3 is explicit:
/// "Active alerts tint the channel strip" — so only `AlertStatus::Active`
/// events tint (mirrors `badge_count`'s filter below). `Acked`/`Dismissed`
/// events are deliberately excluded even though the underlying condition
/// hasn't cleared: spec defines Dismiss as "not a real fault", and an
/// operator who's already Acked a fault has seen and handled it — neither
/// should keep flashing a card red/blue-grey until hysteresis eventually
/// clears it, which for a dismissed false-positive on a spare/muted channel
/// could be the rest of the show.
pub fn card_tints<'a>(
    open_events: impl Iterator<Item = &'a AlertEvent>,
) -> HashMap<u32, AlertTint> {
    let mut best: HashMap<u32, AlertTint> = HashMap::new();
    for event in open_events.filter(|e| matches!(e.status, AlertStatus::Active)) {
        let Some(tint) = AlertTint::for_kind(event.kind) else {
            continue;
        };
        let channel = u32::from(event.channel);
        best.entry(channel)
            .and_modify(|current| {
                if tint.severity() > current.severity() {
                    *current = tint;
                }
            })
            .or_insert(tint);
    }
    best
}

/// Client-mode card tints (TODO M4.8, spec/05 §5.2's client-mode design
/// decision): the mirror's `StateSnapshot::alerts` are wire
/// `proto::AlertEvent`s, converted back to the real `alerts::AlertEvent`
/// (`mictrace_core::wire::alert_event_from_proto`) so [`card_tints`]'s
/// existing, tested logic is reused verbatim rather than duplicated
/// against the wire shape — an event whose `kind`/`status` this build
/// doesn't recognize (a future wire variant) is skipped, same "never guess"
/// convention `alert_event_from_proto` itself documents.
pub fn network_card_tints(alerts: &[mictrace_proto::AlertEvent]) -> HashMap<u32, AlertTint> {
    card_tints(
        alerts
            .iter()
            .filter_map(mictrace_core::wire::alert_event_from_proto)
            .collect::<Vec<_>>()
            .iter(),
    )
}

/// Applies this location's Settings→Alerts view (spec/04 §4.3, spec/05
/// §5.9) to an alert list. The server evaluates and broadcasts every kind
/// regardless of anyone's settings; each location (the server's own window
/// and every client) then hides the kinds it has switched off and shows an
/// alert past its auto-clear age as `Cleared`. Everything downstream (panel
/// rows, badge, card tints, timeline markers) reads the result, so they
/// always agree. `clock` is `(now, sample_rate)`; without one, nothing
/// auto-clears.
pub fn local_view(
    events: impl IntoIterator<Item = AlertEvent>,
    settings: AlertSoundSettings,
    clock: Option<(SampleTime, u32)>,
) -> Vec<AlertEvent> {
    let (now, sample_rate) = clock.unwrap_or((0, 0));
    events
        .into_iter()
        .filter(|e| settings.enabled_for(e.kind))
        .map(|mut e| {
            if settings.auto_cleared(e.kind, e.at, now, sample_rate) {
                e.status = AlertStatus::Cleared;
            }
            e
        })
        .collect()
}

/// [`local_view`] for the wire alerts a client's mirror holds. A kind this
/// build doesn't recognize passes through untouched; the downstream
/// conversions already skip it.
pub fn local_network_view(
    alerts: Vec<mictrace_proto::AlertEvent>,
    settings: AlertSoundSettings,
    clock: Option<(SampleTime, u32)>,
) -> Vec<mictrace_proto::AlertEvent> {
    let (now, sample_rate) = clock.unwrap_or((0, 0));
    alerts
        .into_iter()
        .filter_map(|mut e| {
            let Some(kind) = mictrace_core::wire::alert_kind_from_proto(e.kind) else {
                return Some(e);
            };
            if !settings.enabled_for(kind) {
                return None;
            }
            if settings.auto_cleared(kind, e.at, now, sample_rate) {
                e.status = mictrace_proto::AlertStatus::Cleared;
            }
            Some(e)
        })
        .collect()
}

/// Sidebar badge count (spec/05 §5.8: "Sidebar tab with badge count") —
/// alerts still needing operator attention, i.e. `Active` only. An `Acked`
/// alert has already been seen and handled and a `Dismissed` one was
/// explicitly waved off, so counting either back into the badge would mean
/// acking an alert never actually shrinks the number a tech is chasing.
pub fn badge_count<'a>(open_events: impl Iterator<Item = &'a AlertEvent>) -> usize {
    open_events
        .filter(|e| matches!(e.status, AlertStatus::Active))
        .count()
}

/// Whether an event belongs in the alerts panel's list at all (spec/05
/// §5.8 rev. 2026-08-03): Dismiss means "acked *and* gone" — the row
/// leaves the pane the moment the button lands, while Ack keeps the row
/// listed with its Acked label. The event itself keeps its `Dismissed`
/// status in the engine untouched: the labeling loop (spec/08 §8.5) and
/// the per-`(channel, kind)` dismissal tallies behind threshold
/// suggestions both depend on it, and the underlying condition staying
/// "open" engine-side is what stops the same false positive re-firing
/// every tick until hysteresis clears it.
///
/// Both panel paths apply this — the server's `render_alerts_panel`
/// collection and [`build_network_alert_rows`] below. The server side then
/// re-adds any FD event that still has an open capture (Dismissed
/// included, same as the `Cleared`-with-capture join spec/05 §5.8 already
/// mandates) so a capture never loses its Export/Discard surface.
pub fn listed_in_panel(event: &AlertEvent) -> bool {
    !matches!(event.status, AlertStatus::Dismissed { .. })
}

pub fn kind_label(kind: AlertKind) -> &'static str {
    match kind {
        AlertKind::Peak => "PEAK",
        AlertKind::Fd => "FD",
        AlertKind::Silence => "SILENCE",
        AlertKind::Battery => "BATT",
        AlertKind::LowRf => "RF",
        AlertKind::Interference => "INTERF",
    }
}

/// spec/04 §4.3: "peak value" — the metric that crossed the threshold.
fn value_label(kind: AlertKind, value: f32) -> String {
    match kind {
        AlertKind::Peak | AlertKind::Silence => format!("{value:.1} dBFS"),
        AlertKind::Fd => format!("{value:.0}"),
        AlertKind::Battery => format!("{value:.0}%"),
        AlertKind::LowRf => format!("{value:.0} dBm"),
        // A flag, not a level: there's no number worth showing.
        AlertKind::Interference => "detected".to_owned(),
    }
}

/// spec/08 §8.3: text for the `likely_cause` badge (alerts-panel row) and
/// the Timeline window's alert-marker hover tooltip (`app.rs`'s
/// `paint_timeline_markers`) — the single source of truth for that label so
/// both views read identically.
pub fn likely_cause_label(cause: LikelyCause) -> &'static str {
    match cause {
        LikelyCause::Unknown => "Unknown",
        LikelyCause::RfLink => "RF link",
        LikelyCause::Hardware => "Hardware",
    }
}

/// The cause badge text for an alert of `kind`. Only `AlertKind::Fd`
/// fuses with telemetry (`mictrace_core::alerts`' `fusable`), so only an FD
/// alert's `likely_cause` means anything — every other kind carries
/// `Unknown` forever, and "cause: Unknown" on a Peak or Battery alert reads
/// as "we couldn't tell" when the cause is in fact the kind itself. Those
/// kinds name their own cause instead.
pub fn cause_label(kind: AlertKind, cause: LikelyCause) -> &'static str {
    match kind {
        AlertKind::Fd => likely_cause_label(cause),
        AlertKind::Peak => "Input level",
        AlertKind::Silence => "No signal",
        AlertKind::Battery => "Transmitter battery",
        AlertKind::LowRf => "RF signal",
        AlertKind::Interference => "RF interference",
    }
}

/// spec/08 §8.3: color for the `likely_cause` badge/marker, shared between
/// the alerts panel row (below) and the Timeline window's alert marker tick
/// (`app.rs`'s `paint_timeline_markers`) so a tech sees one consistent color
/// vocabulary in both places. `Unknown` reuses [`tint_color`]'s own `None`
/// fallback gray — the vast majority of alerts (every kind except
/// `AlertKind::Fd` with bound telemetry) never get classified away from it,
/// so their badge/marker looks exactly as it did before this task.
pub fn likely_cause_color(cause: LikelyCause) -> egui::Color32 {
    match cause {
        LikelyCause::Unknown => theme::TEXT_DIM,
        // "The likely cause is an RF problem" is the same concept
        // theme::INFO's "RF, and only RF" already covers -- not a
        // different one that happens to want a similar hue (see
        // theme::CAUSE_HARDWARE's doc comment for the distinction this
        // module draws).
        LikelyCause::RfLink => theme::INFO,
        LikelyCause::Hardware => theme::CAUSE_HARDWARE,
    }
}

fn status_label(status: &AlertStatus) -> &'static str {
    match status {
        AlertStatus::Active => "Active",
        AlertStatus::Acked { .. } => "Acked",
        AlertStatus::Dismissed { .. } => "Dismissed",
        AlertStatus::Cleared => "Cleared",
    }
}

/// "how long ago" for the row's age column: `Xs`, `MmSSs`, or `HhMMm`.
pub fn format_age(age: Duration) -> String {
    let total = age.as_secs();
    if total >= 3600 {
        format!("{}h{:02}m", total / 3600, (total % 3600) / 60)
    } else if total >= 60 {
        format!("{}m{:02}s", total / 60, total % 60)
    } else {
        format!("{total}s")
    }
}

/// An FD alert row's independent capture buffer (spec/08 §"FD event capture
/// buffer", TODO M3.17), summarized as plain data so this module stays
/// `mictrace_engine`-free — `mictrace_engine::fd_capture::FdCapture::
/// duration_secs`/`is_truncated` verbatim, joined in by the caller
/// (`app.rs`'s `render_alerts_panel`, keyed by `AlertRowVm::id`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FdCaptureVm {
    pub duration_secs: f64,
    pub truncated: bool,
}

/// "capture 12.3 s" while still filling, "capture 65 s ⏹ truncated" once it
/// hits the `FD_CAPTURE_MAX_SECS` cap (spec/08 §8.10 "FD event capture buffer").
fn fd_capture_label(capture: FdCaptureVm) -> String {
    if capture.truncated {
        format!("capture {:.0} s ⏹ truncated", capture.duration_secs)
    } else {
        format!("capture {:.1} s", capture.duration_secs)
    }
}

/// One alerts-panel row (spec/05 §5.8: "kind icon, channel, age, peak value,
/// `likely_cause` badge, [▶ replay] [ack]").
#[derive(Debug, Clone, PartialEq)]
pub struct AlertRowVm {
    pub id: u64,
    pub kind_label: &'static str,
    pub tint: Option<AlertTint>,
    pub channel: u32,
    pub channel_label: String,
    pub age: Duration,
    pub value_label: String,
    /// The raw fused cause (spec/08 §8.3, TODO M5.6), kept alongside
    /// `likely_cause_label` so `show()` can color the badge
    /// (`likely_cause_color`) without re-deriving it from the label text.
    pub likely_cause: LikelyCause,
    pub likely_cause_label: &'static str,
    pub status_label: &'static str,
    /// Ack/Dismiss are only legal from `Active` (`mictrace_core::alerts`'
    /// lifecycle) — rows for an already-Acked/Dismissed alert hide those
    /// buttons rather than let a click land on `AlertError::NotActive`.
    pub ackable: bool,
    /// Sample-time to seek to for the "▶ replay" jump: the alert's own
    /// `at`, so the Timeline window opens playing from the moment itself
    /// rather than from the 10 s lead-in of its auto-linked replay range.
    pub replay_at: SampleTime,
    /// `Some` only for `AlertKind::Fd` rows with a still-open capture
    /// (spec/08 §8.10 "FD event capture buffer") — `None` for every other kind,
    /// and for an Fd row whose capture was refused (low-memory channel, or
    /// the store's `FD_CAPTURE_MAX_EVENTS` bound) or already freed.
    pub fd_capture: Option<FdCaptureVm>,
    /// Whether `[Contribute…]` (spec/08 §8.6, TODO M5.14) should render on
    /// this row — `false` for every client-mode row (`build_network_alert_
    /// rows` always passes `false`; contribution needs the local
    /// `ReplayStore`/`AlertEngine`, server-mode-only concepts, same
    /// precedent `fd_capture` above already follows for `ExportFdCapture`).
    pub contribute_allowed: bool,
    /// Whether the session-bound row buttons ("▶ replay", ack, dismiss) are
    /// enabled (TODO M4.21). `false` on a client whose server has no audio
    /// session: they are drawn disabled, not hidden, and the panel's "Ack
    /// all" follows. Orthogonal to `ackable`, which still *hides* Ack/Dismiss
    /// for a resolved alert or a mark-denied connection. Always `true` in
    /// server mode.
    pub actions_enabled: bool,
}

/// An alert/mark age from a sample count at `sample_rate`. A zero rate (a
/// client whose server's audio is stopped) has no elapsed time to report:
/// `Duration::ZERO`, rather than a rate invented to keep the division going.
fn age_from_samples(samples: u64, sample_rate: u32) -> Duration {
    if sample_rate == 0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(samples as f64 / f64::from(sample_rate))
}

/// Builds the panel's rows from the engine's open (non-`Cleared`) events,
/// newest-first (an id is assigned in firing order, so higher = later).
/// `now` is the current absolute sample-time (the tick thread's live edge);
/// age is `now - event.at` converted via `sample_rate`, saturating at zero
/// rather than underflowing if `now` is briefly stale relative to `at`.
pub fn build_alert_rows<'a>(
    open_events: impl Iterator<Item = &'a AlertEvent>,
    channels: &[ChannelEntry],
    now: SampleTime,
    sample_rate: u32,
    fd_captures: &HashMap<u64, FdCaptureVm>,
    contribute_allowed: bool,
) -> Vec<AlertRowVm> {
    let mut rows: Vec<AlertRowVm> = open_events
        .map(|event| {
            let channel_label = channels
                .iter()
                .find(|c| c.id == event.channel)
                .map(|c| format!("Ch {} — {}", c.id + 1, c.name))
                .unwrap_or_else(|| format!("Ch {}", event.channel + 1));
            let age_samples = now.saturating_sub(event.at);
            let age = age_from_samples(age_samples, sample_rate);
            AlertRowVm {
                id: event.id,
                kind_label: kind_label(event.kind),
                tint: AlertTint::for_kind(event.kind),
                channel: u32::from(event.channel),
                channel_label,
                age,
                value_label: value_label(event.kind, event.value),
                likely_cause: event.likely_cause,
                likely_cause_label: cause_label(event.kind, event.likely_cause),
                status_label: status_label(&event.status),
                ackable: matches!(event.status, AlertStatus::Active),
                replay_at: event.at,
                fd_capture: fd_captures.get(&event.id).copied(),
                contribute_allowed,
                actions_enabled: true,
            }
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.id));
    rows
}

/// Client-mode alerts-panel rows (TODO M4.8, spec/05 §5.2's design
/// decision: "Alerts panel from the mirror's alerts"). Converts the
/// mirror's wire `proto::AlertEvent`s/`proto::ChannelSnapshot`s back to the
/// real `alerts::AlertEvent`/`project::ChannelEntry` (`mictrace_core::
/// wire`'s reverse conversions) so [`build_alert_rows`]'s existing, tested
/// row-building logic is reused verbatim — client mode has no local FD
/// event capture buffer (spec/08 §8.10 is a server-mode-only concept, TODO
/// M4.8's scope cut), so `fd_capture` is always `None` on every row here
/// (an empty `fd_captures` map). An event whose `kind`/`status` this build
/// doesn't recognize is skipped, same convention [`network_card_tints`]
/// follows.
///
/// `mark_allowed` is TODO M4.9's affordance-gating heuristic
/// (`mictrace_server::net::client_session::DenialState::mark_allowed`,
/// spec/03 §3.6): `false` once this connection has seen at least one
/// `Event::Denied { permission: Mark, .. }`. ANDed straight into `ackable`
/// — the exact field [`show`] already uses to hide the ack/dismiss buttons
/// on a row Ack/Dismiss isn't legal for (an already-resolved alert), so a
/// mark-denied connection reuses that same hide-don't-disable mechanism
/// rather than needing new UI in [`show`] for this.
pub fn build_network_alert_rows(
    alerts: &[mictrace_proto::AlertEvent],
    channels: &[mictrace_proto::ChannelSnapshot],
    clock: Option<(SampleTime, u32)>,
    mark_allowed: bool,
    actions_enabled: bool,
) -> Vec<AlertRowVm> {
    // `clock` is `(estimated server now, sample rate)`, present only while the
    // server's audio is running (`viewmodel::client_audio_rate`). Without it
    // there is no clock to age against: rows read as just-now (zero age).
    let (now, sample_rate) = clock.unwrap_or((0, 0));
    let core_events: Vec<mictrace_core::alerts::AlertEvent> = alerts
        .iter()
        .filter_map(mictrace_core::wire::alert_event_from_proto)
        // Same dismissed-rows-leave-immediately rule as the server panel
        // ([`listed_in_panel`]) — the mirror keeps carrying a dismissed
        // event until it physically clears server-side, but the pane must
        // not show it. No capture re-add here: client mode has no FD
        // capture store (the scope cut documented above).
        .filter(listed_in_panel)
        .collect();
    let core_channels: Vec<ChannelEntry> = channels
        .iter()
        .map(mictrace_core::wire::channel_entry_from_proto)
        .collect();
    let mut rows = build_alert_rows(
        core_events.iter(),
        &core_channels,
        now,
        sample_rate,
        &HashMap::new(),
        false,
    );
    for row in &mut rows {
        if !mark_allowed {
            row.ackable = false;
        }
        row.actions_enabled = actions_enabled;
    }
    rows
}

/// One "Marks" section row (spec/05 §5.3's marker-pin note, TODO M5.14):
/// enough of a [`MarkedEvent`] to list it and offer `[Contribute…]`. There
/// is no per-mark list UI anywhere else in the app yet (marks otherwise
/// only render as tick pins on the Timeline's level lane, `app.rs`'s
/// `paint_fault_marks`) — this reuses the alerts panel's existing sidebar
/// rather than adding new hit-testing to the waveform lane, which stayed a
/// documented scope cut through M3.13 (`timeline_window.rs`'s own doc
/// comment).
#[derive(Debug, Clone, PartialEq)]
pub struct MarkRowVm {
    pub id: MarkedEventId,
    pub channel: u32,
    pub channel_label: String,
    pub class_label: String,
    pub age: Duration,
}

/// Builds the "Marks" section rows, newest-first — mirrors
/// [`build_alert_rows`]'s channel-label join and age computation. Server-
/// mode only in practice: `app.rs` only ever calls this with the session's
/// own `marked_events` (client mode passes an empty slice, same structural-
/// gating precedent `fd_capture`/`contribute_allowed` above follow).
pub fn build_mark_rows(
    marks: &[MarkedEvent],
    channels: &[ChannelEntry],
    now: SampleTime,
    sample_rate: u32,
) -> Vec<MarkRowVm> {
    let mut rows: Vec<MarkRowVm> = marks
        .iter()
        .map(|mark| {
            let channel_label = channels
                .iter()
                .find(|c| c.id == mark.channel)
                .map(|c| format!("Ch {} — {}", c.id + 1, c.name))
                .unwrap_or_else(|| format!("Ch {}", mark.channel + 1));
            let age_samples = now.saturating_sub(mark.at);
            let age = age_from_samples(age_samples, sample_rate);
            MarkRowVm {
                id: mark.id,
                channel: u32::from(mark.channel),
                channel_label,
                class_label: mark
                    .class
                    .map(|c| c.slug().to_string())
                    .unwrap_or_else(|| "unclassified".to_string()),
                age,
            }
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.id));
    rows
}

/// User actions the panel produces this frame — `show()` collects clicks
/// into this rather than mutating anything itself, so it stays a pure
/// render of the `rows` snapshot it was given (spec/05 §5.10's ViewModel
/// split); `app.rs` applies these against the live `AlertEngine`/transport.
#[derive(Debug, Clone, PartialEq)]
pub enum AlertAction {
    Ack(u64),
    Dismiss(u64),
    AckAll(Vec<u64>),
    /// "Dismiss all" (after its inline confirm): the bulk form of
    /// `Dismiss`, over the same row set "Ack all" targets
    /// ([`bulk_target_ids`]). Each id counts as a false positive in the
    /// threshold-suggestion tallies (spec/08 §8.5), same as a per-row
    /// Dismiss click.
    DismissAll(Vec<u64>),
    ReplayJump {
        channel: u32,
        at: SampleTime,
    },
    Close,
    /// "Export WAV" on an FD row with an open capture (spec/08 §"FD event
    /// capture buffer") — `app.rs` pops a Save-As dialog and writes the
    /// capture's `FdCapture::export_wav`.
    ExportFdCapture(u64),
    /// Explicitly frees an FD row's capture buffer (spec/08 §8.10: freed
    /// when the technician closes/dismisses the alert). Unlike `Dismiss`
    /// (only legal from `Active`, and which also frees the capture as a
    /// side effect), this is available on *any* row with a capture — in
    /// particular a `Cleared` row, which has no ack/dismiss buttons at all
    /// but still holds up to ~6 MB of frozen audio the technician is done
    /// with. Wired straight to `FdCaptureStore::remove`, not through
    /// `AlertEngine`.
    FreeCapture(u64),
    /// "Apply" on a threshold-suggestion banner row (TODO M5.13, spec/08
    /// §8.5) — `app.rs` calls `AlertEngine::apply_threshold_suggestion`
    /// directly (server-mode local state, no `Command`/wire round-trip;
    /// see [`ThresholdSuggestion`]'s own "local" doc note).
    ApplySuggestion(ThresholdSuggestion),
    /// "Not now" on a threshold-suggestion banner row — clears the tally
    /// without applying anything (`AlertEngine::acknowledge_suggestion`).
    DismissSuggestion {
        channel: ChannelId,
        kind: AlertKind,
    },
    /// "[Contribute…]" on an alert row (spec/08 §8.6, spec/05 §5.8, TODO
    /// M5.14) — `app.rs` gathers this alert's channel/mic/features/
    /// telemetry into a `contribute_dialog::ContributePrefill` and opens
    /// the consent-gated export dialog.
    Contribute(u64),
    /// "[Contribute…]" on a "Marks" section row (spec/08 §8.6, spec/05
    /// §5.3, TODO M5.14) — same dialog, fed from a `MarkedEvent` instead.
    ContributeMark(MarkedEventId),
}

/// Which bulk action's inline confirm is showing. One slot for both, so
/// "Ack all" and "Dismiss all" can never both be pending at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkVerdict {
    Ack,
    Dismiss,
}

/// The ids a bulk "Ack all"/"Dismiss all" applies to: rows where per-row
/// ack/dismiss is both legal (`ackable`, so `Active`) and enabled
/// (`actions_enabled`). That's the same set whose own buttons are live, so a
/// bulk action never targets a row the technician couldn't click directly.
pub fn bulk_target_ids(rows: &[AlertRowVm]) -> Vec<u64> {
    rows.iter()
        .filter(|r| r.ackable && r.actions_enabled)
        .map(|r| r.id)
        .collect()
}

/// The `Some` arm's raw RGB is `AlertTint::rgb`'s own tuple, deliberately
/// unchanged by X.39: it's shared verbatim with `channel_card::
/// paint_alert_tint`'s grid card tint (`app.rs`'s call site), so this
/// panel's kind label reads the exact colour the card itself is tinted --
/// retuning it here without retuning the grid would desync the two.
/// `None` (no open tint) is genuinely chrome-only, so it routes through
/// [`theme::TEXT_DIM`] instead of a bare `Color32::GRAY` literal.
fn tint_color(tint: Option<AlertTint>) -> egui::Color32 {
    match tint {
        Some(t) => {
            let (r, g, b) = t.rgb();
            egui::Color32::from_rgb(r, g, b)
        }
        None => theme::TEXT_DIM,
    }
}

/// Renders the alerts panel body (spec/05 §5.8) into `ui`: threshold
/// suggestions (TODO M5.13, spec/08 §8.5), "Ack all"/"Dismiss all" (each
/// with an inline confirm, `bulk_confirm` tracks which one, if any, is
/// currently showing), and one row per open alert. Per-kind sound is configured from
/// Settings→Alerts (`settings::show_alerts`) instead of here — see that
/// function's doc comment for why it moved. Returns whatever actions were
/// clicked this frame; never mutates `rows`/`suggestions` or the engine
/// directly.
pub fn show(
    ui: &mut egui::Ui,
    rows: &[AlertRowVm],
    mark_rows: &[MarkRowVm],
    suggestions: &[ThresholdSuggestion],
    bulk_confirm: &mut Option<BulkVerdict>,
) -> Vec<AlertAction> {
    let mut actions = Vec::new();
    ui.horizontal(|ui| {
        ui.heading("Alerts");
        if ui.small_button("✕").on_hover_text("Close").clicked() {
            actions.push(AlertAction::Close);
        }
    });

    // Rendered ahead of the empty-alerts early return below: a suggestion is
    // driven by *historical* dismissal counts (`mictrace_core::alerts::
    // AlertEngine::threshold_suggestions`), independent of whether any
    // alert happens to be open right now — every alert that fed the tally
    // may well have already cleared.
    if !suggestions.is_empty() {
        ui.separator();
        ui.label("Suggestions");
        for suggestion in suggestions {
            md3::card(ui).show(ui, |ui| {
                ui.small(suggestion.message());
                ui.horizontal(|ui| {
                    // One of these renders per suggestion, so neither is
                    // "the one recommended action" a Filled button marks
                    // (X.39) -- that's "Ack all"/"Yes" below, the panel's
                    // only singular bulk action.
                    if md3::outlined_button(ui, "Apply").clicked() {
                        actions.push(AlertAction::ApplySuggestion(*suggestion));
                    }
                    if md3::text_button(ui, "Not now").clicked() {
                        actions.push(AlertAction::DismissSuggestion {
                            channel: suggestion.channel,
                            kind: suggestion.kind,
                        });
                    }
                });
            });
        }
        ui.separator();
    }

    if rows.is_empty() {
        ui.label("No alerts.");
    } else {
        show_alert_rows(ui, rows, bulk_confirm, &mut actions);
    }

    // Always rendered, empty or not. Hiding the section until the first mark
    // existed meant a technician had no way to discover what marking is for,
    // and — since a successful mark is otherwise silent — no way to tell "I
    // haven't marked anything" from "marking is broken".
    show_mark_rows(ui, mark_rows, &mut actions);

    actions
}

/// The "Ack all"/"Dismiss all" controls plus the scrollable alert-row list
/// — split out of [`show`] so the empty-alerts/marks-still-present case
/// (handled by `show`'s own caller-facing early branch above) doesn't have
/// to duplicate this block.
fn show_alert_rows(
    ui: &mut egui::Ui,
    rows: &[AlertRowVm],
    bulk_confirm: &mut Option<BulkVerdict>,
    actions: &mut Vec<AlertAction>,
) {
    ui.horizontal(|ui| {
        if let Some(verdict) = *bulk_confirm {
            ui.label(match verdict {
                BulkVerdict::Ack => "Ack all open alerts?",
                BulkVerdict::Dismiss => "Dismiss all open alerts as false positives?",
            });
            // The confirm prompt's recommended path forward -- Filled;
            // Cancel is the lowest emphasis available (X.39). Never shown
            // at the same time as "Ack all" below (mutually exclusive on
            // `bulk_confirm`), so this panel never has two Filled buttons
            // on screen at once.
            if md3::filled_button(ui, "Yes").clicked() {
                let ids = bulk_target_ids(rows);
                actions.push(match verdict {
                    BulkVerdict::Ack => AlertAction::AckAll(ids),
                    BulkVerdict::Dismiss => AlertAction::DismissAll(ids),
                });
                *bulk_confirm = None;
            }
            if md3::text_button(ui, "Cancel").clicked() {
                *bulk_confirm = None;
            }
        } else {
            let mut clicked = None;
            ui.add_enabled_ui(rows.iter().any(|r| r.ackable && r.actions_enabled), |ui| {
                // "Ack all" stays the panel's one Filled action (X.39);
                // "Dismiss all" is the lower-emphasis Outlined, since it
                // also feeds the false-positive tallies (spec/08 §8.5) and
                // shouldn't read as the default bulk action.
                if md3::filled_button(ui, "Ack all").clicked() {
                    clicked = Some(BulkVerdict::Ack);
                }
                if md3::outlined_button(ui, "Dismiss all").clicked() {
                    clicked = Some(BulkVerdict::Dismiss);
                }
            });
            if clicked.is_some() {
                *bulk_confirm = clicked;
            }
        }
    });

    // Bounded, and allowed to shrink vertically to its content. With
    // `auto_shrink([false, false])` and no `max_height` this scroll area
    // expanded to fill the sidebar's entire remaining height, so the "Marks"
    // section rendered after it landed below the visible area and was
    // unreachable whenever any alert existed at all — the same failure the
    // Timeline drag-select toolbar hit in M3.13 (`app.rs`'s own note there).
    // Vertical auto-shrink keeps a short list short; the cap keeps a long one
    // from pushing Marks off the bottom again, while still leaving the
    // alert list the lion's share of the space.
    let marks_reserve = 220.0;
    let alerts_max = (ui.available_height() - marks_reserve).max(160.0);
    egui::ScrollArea::vertical()
        .id_salt("alerts-rows")
        .auto_shrink([false, true])
        .max_height(alerts_max)
        .show(ui, |ui| {
            for row in rows {
                // One raised card per alert -- md3::card in place of
                // egui's default `ui.group()` frame (X.39).
                md3::card(ui).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(tint_color(row.tint), row.kind_label);
                        ui.label(&row.channel_label);
                        ui.small(format_age(row.age));
                    });
                    ui.horizontal(|ui| {
                        ui.label(&row.value_label);
                        // spec/08 §8.3: "UIs render it as a badge on the
                        // alert row" -- a small colored tag, same color
                        // vocabulary as the Timeline window's alert marker
                        // (`likely_cause_color`).
                        ui.colored_label(
                            likely_cause_color(row.likely_cause),
                            format!("cause: {}", row.likely_cause_label),
                        );
                        ui.small(row.status_label);
                    });
                    if let Some(capture) = row.fd_capture {
                        ui.horizontal(|ui| {
                            ui.small(fd_capture_label(capture));
                            // Per-row actions, several on screen at once --
                            // the lowest emphasis available rather than a
                            // bordered control repeated down the whole
                            // list (X.39).
                            if md3::text_button(ui, "Export WAV").clicked() {
                                actions.push(AlertAction::ExportFdCapture(row.id));
                            }
                            // On an `Active` row Dismiss below already frees
                            // the capture; this is the only way to free one
                            // on a `Cleared` row (spec/08 §8.10), which has
                            // no ack/dismiss buttons at all.
                            if md3::text_button(ui, "Discard capture").clicked() {
                                actions.push(AlertAction::FreeCapture(row.id));
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        // Session-bound (they send `Listen`/`AckAlert`): drawn
                        // disabled, not hidden, while the server has no audio
                        // session (TODO M4.21). One `add_enabled_ui` scope, so
                        // the widget ids don't change when it toggles.
                        ui.add_enabled_ui(row.actions_enabled, |ui| {
                            if md3::text_button(ui, "▶ replay").clicked() {
                                actions.push(AlertAction::ReplayJump {
                                    channel: row.channel,
                                    at: row.replay_at,
                                });
                            }
                            if row.ackable {
                                if md3::text_button(ui, "ack").clicked() {
                                    actions.push(AlertAction::Ack(row.id));
                                }
                                if md3::text_button(ui, "dismiss").clicked() {
                                    actions.push(AlertAction::Dismiss(row.id));
                                }
                            }
                        });
                        // spec/08 §8.6, spec/05 §5.8: the alert-side
                        // [Contribute…] entry point (TODO M5.14) — opens
                        // the consent-gated *.mtfixture export dialog.
                        // Server-mode only (`row.contribute_allowed`'s own
                        // doc comment).
                        if row.contribute_allowed && md3::text_button(ui, "Contribute…").clicked()
                        {
                            actions.push(AlertAction::Contribute(row.id));
                        }
                    });
                });
            }
        });
}

/// The "Marks" section (spec/08 §8.6, spec/05 §5.3, TODO M5.14) — split out
/// of [`show`] the same way [`show_alert_rows`] is, and only called when
/// `mark_rows` is non-empty.
fn show_mark_rows(ui: &mut egui::Ui, mark_rows: &[MarkRowVm], actions: &mut Vec<AlertAction>) {
    ui.separator();
    ui.label("Marks");
    if mark_rows.is_empty() {
        ui.small("No marks yet — drag-select on a Timeline window, then \"Mark as fault…\".");
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("mark-rows")
        .auto_shrink([false, false])
        .max_height(200.0)
        .show(ui, |ui| {
            for row in mark_rows {
                md3::card(ui).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(&row.channel_label);
                        ui.small(&row.class_label);
                        ui.small(format_age(row.age));
                    });
                    // spec/08 §8.6, spec/05 §5.3: the mark-side
                    // [Contribute…] entry point (TODO M5.14) — and the only
                    // route for a fault FD never fired on, since the
                    // Timeline's drag-select toolbar deliberately has no
                    // [Contribute…] of its own: the tech marks it there and
                    // contributes it here. Marks are always server-mode-only
                    // here (`app.rs` only ever feeds `mark_rows` from the
                    // local session) — see `build_mark_rows`'s own doc
                    // comment.
                    if md3::text_button(ui, "Contribute…").clicked() {
                        actions.push(AlertAction::ContributeMark(row.id));
                    }
                });
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::alerts::AlertStatus;

    fn event(id: u64, kind: AlertKind, channel: u16, at: u64, value: f32) -> AlertEvent {
        AlertEvent {
            id,
            kind,
            channel,
            at,
            value,
            replay_range: at.saturating_sub(480_000)..at + 240_000,
            likely_cause: LikelyCause::Unknown,
            status: AlertStatus::Active,
        }
    }

    #[test]
    fn bulk_target_ids_skips_unackable_and_disabled_rows() {
        let mut acked = event(2, AlertKind::Peak, 1, 0, -0.2);
        acked.status = AlertStatus::Acked {
            by: "x".to_string(),
        };
        let events = [
            event(1, AlertKind::Peak, 1, 0, -0.2),
            acked,
            event(3, AlertKind::Peak, 1, 0, -0.2),
        ];
        let mut rows = build_alert_rows(
            events.iter(),
            &channels(),
            0,
            48_000,
            &HashMap::new(),
            false,
        );
        assert_eq!(bulk_target_ids(&rows), vec![3, 1]);
        rows.iter_mut().find(|r| r.id == 3).unwrap().actions_enabled = false;
        assert_eq!(bulk_target_ids(&rows), vec![1]);
    }

    #[test]
    fn only_fd_alerts_show_the_fused_cause() {
        assert_eq!(cause_label(AlertKind::Fd, LikelyCause::Unknown), "Unknown");
        assert_eq!(cause_label(AlertKind::Fd, LikelyCause::RfLink), "RF link");
        for kind in [
            AlertKind::Peak,
            AlertKind::Silence,
            AlertKind::Battery,
            AlertKind::LowRf,
            AlertKind::Interference,
        ] {
            assert_ne!(
                cause_label(kind, LikelyCause::Unknown),
                "Unknown",
                "{kind:?}"
            );
        }
    }

    #[test]
    fn sound_level_cycles_off_soft_loud_off() {
        assert_eq!(SoundLevel::Off.cycle(), SoundLevel::Soft);
        assert_eq!(SoundLevel::Soft.cycle(), SoundLevel::Loud);
        assert_eq!(SoundLevel::Loud.cycle(), SoundLevel::Off);
    }

    #[test]
    fn sound_settings_level_for_routes_by_kind() {
        let mut settings = AlertSoundSettings {
            peak: SoundLevel::Loud,
            fd: SoundLevel::Off,
            silence: SoundLevel::Soft,
            ..AlertSoundSettings::default()
        };
        assert_eq!(settings.level_for(AlertKind::Peak), SoundLevel::Loud);
        assert_eq!(settings.level_for(AlertKind::Fd), SoundLevel::Off);
        assert_eq!(settings.level_for(AlertKind::Silence), SoundLevel::Soft);
        assert_eq!(settings.level_for(AlertKind::Battery), SoundLevel::Off);
        assert_eq!(settings.level_for(AlertKind::LowRf), SoundLevel::Off);

        settings.set_level_for(AlertKind::Fd, SoundLevel::Loud);
        assert_eq!(settings.level_for(AlertKind::Fd), SoundLevel::Loud);
        settings.set_level_for(AlertKind::Battery, SoundLevel::Loud);
        assert_eq!(settings.level_for(AlertKind::Battery), SoundLevel::Loud);
        settings.set_level_for(AlertKind::LowRf, SoundLevel::Soft);
        assert_eq!(settings.level_for(AlertKind::LowRf), SoundLevel::Soft);
    }

    #[test]
    fn per_kind_enable_toggles_independently() {
        let mut settings = AlertSoundSettings::default();
        settings.set_enabled_for(AlertKind::Silence, false);
        settings.set_enabled_for(AlertKind::Battery, false);
        assert!(!settings.enabled_for(AlertKind::Silence));
        assert!(settings.enabled_for(AlertKind::Peak));
        settings.set_auto_clear_for(AlertKind::Fd, 30);
        assert_eq!(settings.auto_clear_for(AlertKind::Fd), 30);
        assert_eq!(settings.auto_clear_for(AlertKind::Peak), 0);
        settings.set_enabled_for(AlertKind::Silence, true);
        assert!(settings.enabled_for(AlertKind::Silence));
        assert!(!settings.enabled_for(AlertKind::Battery));
    }

    /// Files saved before the SCP -> FD rename persisted this struct with
    /// the old `scp` field name (JSON show files back then; the
    /// `~/.mictrace/client_alert_settings.json` import still reads this
    /// struct as JSON). `#[serde(alias = "scp")]` must keep that name
    /// loadable indefinitely, mirroring `mictrace_core::alerts`'
    /// `deserializes_pre_rename_scp_field_and_variant_names`.
    #[test]
    fn deserializes_pre_rename_scp_field_name() {
        let settings: AlertSoundSettings =
            serde_json::from_str(r#"{"peak":"Loud","scp":"Soft","silence":"Soft"}"#)
                .expect("old-name AlertSoundSettings JSON must still deserialize");
        assert_eq!(settings.fd, SoundLevel::Soft);
    }

    #[test]
    fn chime_samples_empty_when_off_or_zero_sample_rate() {
        assert!(chime_samples(AlertKind::Peak, SoundLevel::Off, 48_000).is_empty());
        assert!(chime_samples(AlertKind::Peak, SoundLevel::Loud, 0).is_empty());
    }

    #[test]
    fn chime_samples_nonempty_and_louder_for_loud_than_soft() {
        let soft = chime_samples(AlertKind::Silence, SoundLevel::Soft, 48_000);
        let loud = chime_samples(AlertKind::Silence, SoundLevel::Loud, 48_000);
        assert!(!soft.is_empty());
        assert!(!loud.is_empty());
        let soft_peak = soft.iter().cloned().fold(0.0_f32, f32::max);
        let loud_peak = loud.iter().cloned().fold(0.0_f32, f32::max);
        assert!(loud_peak > soft_peak);
    }

    #[test]
    fn chime_samples_peak_kind_is_a_longer_double_beep() {
        let peak_kind = chime_samples(AlertKind::Peak, SoundLevel::Loud, 48_000);
        let other_kind = chime_samples(AlertKind::Silence, SoundLevel::Loud, 48_000);
        assert!(
            peak_kind.len() > other_kind.len() * 3 / 2,
            "Peak's double-beep should be noticeably longer than a single tone"
        );
    }

    #[test]
    fn sounds_for_newly_fired_skips_kinds_disabled_at_this_location() {
        let mut settings = AlertSoundSettings::default();
        settings.set_enabled_for(AlertKind::Peak, false);
        let fired = [
            event(0, AlertKind::Peak, 1, 0, -0.5),
            event(1, AlertKind::Silence, 2, 0, -70.0),
        ];
        let sounds = sounds_for_newly_fired(fired.iter(), settings);
        assert_eq!(sounds, vec![(AlertKind::Silence, SoundLevel::Soft)]);
    }

    #[test]
    fn sounds_for_newly_fired_drops_off_configured_kinds() {
        let settings = AlertSoundSettings {
            peak: SoundLevel::Loud,
            fd: SoundLevel::Off,
            silence: SoundLevel::Soft,
            ..AlertSoundSettings::default()
        };
        let fired = [
            event(0, AlertKind::Peak, 1, 0, -0.5),
            event(1, AlertKind::Fd, 2, 0, 75.0),
            event(2, AlertKind::Silence, 3, 0, -70.0),
        ];
        let sounds = sounds_for_newly_fired(fired.iter(), settings);
        assert_eq!(
            sounds,
            vec![
                (AlertKind::Peak, SoundLevel::Loud),
                (AlertKind::Silence, SoundLevel::Soft),
            ]
        );
    }

    #[test]
    fn card_tints_picks_highest_severity_kind_per_channel() {
        let events = [
            event(0, AlertKind::Silence, 5, 0, -70.0),
            event(1, AlertKind::Peak, 5, 0, -0.2),
            event(2, AlertKind::Fd, 7, 0, 75.0),
        ];
        let tints = card_tints(events.iter());
        assert_eq!(tints.get(&5), Some(&AlertTint::Peak));
        assert_eq!(tints.get(&7), Some(&AlertTint::Fd));
        assert_eq!(tints.get(&9), None);
    }

    #[test]
    fn card_tints_ignores_battery_and_lowrf_kinds() {
        let events = [event(0, AlertKind::Battery, 1, 0, 15.0)];
        let tints = card_tints(events.iter());
        assert!(tints.is_empty());
    }

    /// spec/04 §4.3: "Active alerts tint the channel strip". An Acked or
    /// Dismissed alert has been seen/handled or waved off as not-real, so it
    /// must not keep tinting the card even though it's still `open` (not yet
    /// `Cleared`) — regression test for the card-tints-everything-open bug.
    #[test]
    fn card_tints_excludes_acked_and_dismissed_only_active_tints() {
        let mut acked = event(0, AlertKind::Peak, 1, 0, -0.2);
        acked.status = AlertStatus::Acked {
            by: "x".to_string(),
        };
        let mut dismissed = event(1, AlertKind::Silence, 2, 0, -70.0);
        dismissed.status = AlertStatus::Dismissed {
            by: "x".to_string(),
        };
        let active = event(2, AlertKind::Fd, 3, 0, 75.0);
        let events = [acked, dismissed, active];
        let tints = card_tints(events.iter());
        assert_eq!(tints.get(&1), None);
        assert_eq!(tints.get(&2), None);
        assert_eq!(tints.get(&3), Some(&AlertTint::Fd));
    }

    #[test]
    fn badge_count_counts_only_active_not_acked_or_dismissed() {
        let mut acked = event(0, AlertKind::Peak, 1, 0, -0.2);
        acked.status = AlertStatus::Acked {
            by: "x".to_string(),
        };
        let mut dismissed = event(1, AlertKind::Silence, 2, 0, -70.0);
        dismissed.status = AlertStatus::Dismissed {
            by: "x".to_string(),
        };
        let active = event(2, AlertKind::Fd, 3, 0, 75.0);
        let events = [acked, dismissed, active];
        assert_eq!(badge_count(events.iter()), 1);
    }

    fn channels() -> Vec<ChannelEntry> {
        vec![
            ChannelEntry {
                id: 1,
                name: "Anna".into(),
                mic_link: None,
                mic_check: Default::default(),
                actor_link: None,
                spare: false,
            },
            ChannelEntry {
                id: 2,
                name: "Ben".into(),
                mic_link: None,
                mic_check: Default::default(),
                actor_link: None,
                spare: false,
            },
        ]
    }

    #[test]
    fn build_alert_rows_joins_channel_name_and_computes_age() {
        let events = [event(0, AlertKind::Peak, 1, 480_000, -0.2)];
        // now = at + 2s worth of samples at 48kHz.
        let rows = build_alert_rows(
            events.iter(),
            &channels(),
            480_000 + 96_000,
            48_000,
            &HashMap::new(),
            true,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].channel_label, "Ch 2 — Anna");
        assert_eq!(rows[0].age, Duration::from_secs(2));
        assert_eq!(rows[0].value_label, "-0.2 dBFS");
        assert!(rows[0].ackable);
        assert_eq!(rows[0].replay_at, events[0].at);
        assert!(rows[0].contribute_allowed);
    }

    #[test]
    fn build_alert_rows_contribute_allowed_reflects_the_flag() {
        let events = [event(0, AlertKind::Peak, 1, 0, -0.2)];
        let rows = build_alert_rows(
            events.iter(),
            &channels(),
            0,
            48_000,
            &HashMap::new(),
            false,
        );
        assert!(!rows[0].contribute_allowed);
    }

    #[test]
    fn build_alert_rows_falls_back_to_bare_channel_number_when_unmatched() {
        let events = [event(0, AlertKind::Fd, 99, 0, 75.0)];
        let rows = build_alert_rows(events.iter(), &channels(), 0, 48_000, &HashMap::new(), true);
        assert_eq!(rows[0].channel_label, "Ch 100");
    }

    #[test]
    fn build_alert_rows_age_saturates_at_zero_when_now_precedes_at() {
        let events = [event(0, AlertKind::Peak, 1, 480_000, -0.2)];
        let rows = build_alert_rows(events.iter(), &channels(), 0, 48_000, &HashMap::new(), true);
        assert_eq!(rows[0].age, Duration::ZERO);
    }

    #[test]
    fn build_alert_rows_sorts_newest_first() {
        let events = [
            event(0, AlertKind::Peak, 1, 0, -0.2),
            event(1, AlertKind::Silence, 2, 100, -70.0),
            event(2, AlertKind::Fd, 1, 200, 75.0),
        ];
        let rows = build_alert_rows(
            events.iter(),
            &channels(),
            1_000,
            48_000,
            &HashMap::new(),
            true,
        );
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 1, 0]);
    }

    #[test]
    fn build_alert_rows_non_active_status_is_not_ackable() {
        let mut acked = event(0, AlertKind::Peak, 1, 0, -0.2);
        acked.status = AlertStatus::Acked {
            by: "x".to_string(),
        };
        let rows = build_alert_rows(
            std::iter::once(&acked),
            &channels(),
            0,
            48_000,
            &HashMap::new(),
            true,
        );
        assert!(!rows[0].ackable);
        assert_eq!(rows[0].status_label, "Acked");
    }

    #[test]
    fn build_alert_rows_joins_fd_capture_info_only_for_matching_ids() {
        let events = [
            event(0, AlertKind::Fd, 1, 0, 75.0),
            event(1, AlertKind::Peak, 2, 0, -0.2),
        ];
        let mut captures = HashMap::new();
        captures.insert(
            0,
            FdCaptureVm {
                duration_secs: 12.3,
                truncated: false,
            },
        );
        let rows = build_alert_rows(events.iter(), &channels(), 0, 48_000, &captures, true);
        let fd_row = rows.iter().find(|r| r.id == 0).unwrap();
        assert_eq!(
            fd_row.fd_capture,
            Some(FdCaptureVm {
                duration_secs: 12.3,
                truncated: false,
            })
        );
        let peak_row = rows.iter().find(|r| r.id == 1).unwrap();
        assert_eq!(peak_row.fd_capture, None);
    }

    /// spec/08 §8.10: a frozen FD capture must still be reachable after its
    /// alert clears -- `build_alert_rows` is fed `Cleared` events with an
    /// open capture by `app.rs`'s `render_alerts_panel` (not filtered out
    /// like an ordinary `Cleared` row would be), and must still join the
    /// capture info in and keep it un-ackable (`Dismiss`/`Ack` are only
    /// legal from `Active`).
    #[test]
    fn build_alert_rows_keeps_a_cleared_row_with_its_capture_but_not_ackable() {
        let mut cleared = event(0, AlertKind::Fd, 1, 0, 75.0);
        cleared.status = AlertStatus::Cleared;
        let mut captures = HashMap::new();
        captures.insert(
            0,
            FdCaptureVm {
                duration_secs: 40.0,
                truncated: false,
            },
        );
        let rows = build_alert_rows(
            std::iter::once(&cleared),
            &channels(),
            0,
            48_000,
            &captures,
            true,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status_label, "Cleared");
        assert!(!rows[0].ackable);
        assert_eq!(
            rows[0].fd_capture,
            Some(FdCaptureVm {
                duration_secs: 40.0,
                truncated: false,
            })
        );
    }

    #[test]
    fn fd_capture_label_shows_truncated_marker_only_once_capped() {
        assert_eq!(
            fd_capture_label(FdCaptureVm {
                duration_secs: 12.34,
                truncated: false,
            }),
            "capture 12.3 s"
        );
        assert_eq!(
            fd_capture_label(FdCaptureVm {
                duration_secs: 65.0,
                truncated: true,
            }),
            "capture 65 s ⏹ truncated"
        );
    }

    #[test]
    fn format_age_formats_seconds_minutes_and_hours() {
        assert_eq!(format_age(Duration::from_secs(45)), "45s");
        assert_eq!(format_age(Duration::from_secs(134)), "2m14s");
        assert_eq!(format_age(Duration::from_secs(3723)), "1h02m");
    }

    // --- TODO M4.8: client-mode (wire-typed) alerts view-model tests ------

    fn wire_alert(
        id: u64,
        kind: mictrace_proto::AlertKind,
        channel: u16,
        status: mictrace_proto::AlertStatus,
    ) -> mictrace_proto::AlertEvent {
        mictrace_proto::AlertEvent::new(
            id,
            kind,
            channel,
            0,
            72.0,
            mictrace_proto::TimeRange::new(0, 480_000),
            mictrace_proto::LikelyCause::Unknown,
            status,
        )
    }

    #[test]
    fn local_network_view_drops_kinds_disabled_at_this_location() {
        use mictrace_proto::{AlertKind as K, AlertStatus as S};
        let mut settings = AlertSoundSettings::default();
        settings.set_enabled_for(AlertKind::Silence, false);
        settings.set_enabled_for(AlertKind::LowRf, false);
        let wire = vec![
            wire_alert(1, K::Silence, 0, S::Active),
            wire_alert(2, K::LowRf, 1, S::Active),
            wire_alert(3, K::Peak, 2, S::Active),
        ];
        let kept = local_network_view(wire, settings, None);
        assert_eq!(kept.iter().map(|e| e.id).collect::<Vec<_>>(), vec![3]);
        assert!(!network_card_tints(&kept).contains_key(&0));
    }

    #[test]
    fn local_network_view_auto_clears_by_this_locations_age_only() {
        use mictrace_proto::{AlertKind as K, AlertStatus as S};
        let rate = 48_000;
        // The server never auto-cleared it: still Active on the wire.
        let wire = vec![wire_alert(1, K::Peak, 0, S::Active)];
        // Never (the default): stays Active however old it gets.
        let never = local_network_view(
            wire.clone(),
            AlertSoundSettings::default(),
            Some((600 * rate, rate as u32)),
        );
        assert_eq!(never[0].status, S::Active);
        // 5 s here: Active at 4.9 s, Cleared from 5 s, and no longer tints.
        let mut settings = AlertSoundSettings::default();
        settings.set_auto_clear_for(AlertKind::Peak, 5);
        let young = local_network_view(wire.clone(), settings, Some((5 * rate - 1, rate as u32)));
        assert_eq!(young[0].status, S::Active);
        let old = local_network_view(wire.clone(), settings, Some((5 * rate, rate as u32)));
        assert_eq!(old[0].status, S::Cleared);
        assert!(network_card_tints(&old).is_empty());
        // No clock (server audio stopped): nothing auto-clears.
        let no_clock = local_network_view(wire, settings, None);
        assert_eq!(no_clock[0].status, S::Active);
    }

    #[test]
    fn local_view_hides_disabled_kinds_and_auto_clears_any_open_status() {
        let mut settings = AlertSoundSettings::default();
        settings.set_enabled_for(AlertKind::Silence, false);
        settings.set_auto_clear_for(AlertKind::Peak, 2);
        let mut acked = event(1, AlertKind::Peak, 1, 0, -0.5);
        acked.status = AlertStatus::Acked { by: "booth".into() };
        let events = vec![
            event(0, AlertKind::Silence, 0, 0, -70.0),
            acked,
            event(2, AlertKind::Fd, 2, 0, 75.0),
        ];
        let view = local_view(events, settings, Some((96_000, 48_000)));
        assert_eq!(view.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(view[0].status, AlertStatus::Cleared);
        assert_eq!(view[1].status, AlertStatus::Active);
    }

    #[test]
    fn network_card_tints_matches_the_server_mode_tint_for_the_same_alert() {
        let wire = vec![wire_alert(
            1,
            mictrace_proto::AlertKind::Fd,
            2,
            mictrace_proto::AlertStatus::Active,
        )];
        let tints = network_card_tints(&wire);
        assert_eq!(tints.get(&2), Some(&AlertTint::Fd));
    }

    #[test]
    fn network_card_tints_only_tints_active_alerts_like_server_mode_does() {
        let wire = vec![wire_alert(
            1,
            mictrace_proto::AlertKind::Peak,
            2,
            mictrace_proto::AlertStatus::Acked {
                by: "someone".into(),
            },
        )];
        let tints = network_card_tints(&wire);
        assert!(tints.is_empty());
    }

    #[test]
    fn network_card_tints_skips_a_battery_and_lowrf_alert_same_as_server_mode() {
        let wire = vec![wire_alert(
            1,
            mictrace_proto::AlertKind::Battery,
            2,
            mictrace_proto::AlertStatus::Active,
        )];
        assert!(network_card_tints(&wire).is_empty());
    }

    fn wire_channels() -> Vec<mictrace_proto::ChannelSnapshot> {
        vec![mictrace_proto::ChannelSnapshot::new(
            2,
            "Ben".into(),
            mictrace_proto::CheckState::Unchecked,
        )]
    }

    #[test]
    fn build_network_alert_rows_joins_channel_name_and_computes_age() {
        let wire = vec![wire_alert(
            9,
            mictrace_proto::AlertKind::Fd,
            2,
            mictrace_proto::AlertStatus::Active,
        )];
        let rows =
            build_network_alert_rows(&wire, &wire_channels(), Some((480_000, 48_000)), true, true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 9);
        assert!(rows[0].channel_label.contains("Ben"));
        assert_eq!(rows[0].age, Duration::from_secs(10));
        assert!(rows[0].ackable);
        // Client mode never has a local FD capture buffer (spec/08 §8.10
        // is server-mode-only) -- even an `AlertKind::Fd` row reads `None`.
        assert_eq!(rows[0].fd_capture, None);
    }

    #[test]
    fn build_network_alert_rows_sorts_newest_first_like_server_mode() {
        let wire = vec![
            wire_alert(
                1,
                mictrace_proto::AlertKind::Peak,
                2,
                mictrace_proto::AlertStatus::Active,
            ),
            wire_alert(
                5,
                mictrace_proto::AlertKind::Silence,
                2,
                mictrace_proto::AlertStatus::Active,
            ),
        ];
        let rows = build_network_alert_rows(&wire, &wire_channels(), Some((0, 48_000)), true, true);
        assert_eq!(rows[0].id, 5);
        assert_eq!(rows[1].id, 1);
    }

    /// spec/05 §5.8 rev. 2026-08-03: dismiss = "acked and gone" — a
    /// dismissed row leaves the client pane entirely, while a cleared one
    /// (fed here directly, as the capture re-add does server-side) is
    /// listed but not ackable.
    #[test]
    fn build_network_alert_rows_drops_dismissed_and_keeps_cleared_unackable() {
        let wire = vec![
            wire_alert(
                1,
                mictrace_proto::AlertKind::Peak,
                2,
                mictrace_proto::AlertStatus::Dismissed { by: "x".into() },
            ),
            wire_alert(
                2,
                mictrace_proto::AlertKind::Peak,
                2,
                mictrace_proto::AlertStatus::Cleared,
            ),
            wire_alert(
                3,
                mictrace_proto::AlertKind::Peak,
                2,
                mictrace_proto::AlertStatus::Active,
            ),
        ];
        let rows = build_network_alert_rows(&wire, &wire_channels(), Some((0, 48_000)), true, true);
        let ids: Vec<u64> = rows.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            [3, 2],
            "the dismissed row (id 1) is gone, newest first"
        );
        assert!(rows.iter().all(|r| r.id != 1));
        assert!(!rows.iter().find(|r| r.id == 2).unwrap().ackable);
        assert!(rows.iter().find(|r| r.id == 3).unwrap().ackable);
    }

    /// The rule both panel paths share (spec/05 §5.8 rev. 2026-08-03):
    /// Ack keeps the row, Dismiss removes it.
    #[test]
    fn listed_in_panel_keeps_active_and_acked_drops_dismissed() {
        let active = event(0, AlertKind::Peak, 1, 0, -0.5);
        let mut acked = event(1, AlertKind::Peak, 1, 0, -0.5);
        acked.status = AlertStatus::Acked { by: "Cole".into() };
        let mut dismissed = event(2, AlertKind::Peak, 1, 0, -0.5);
        dismissed.status = AlertStatus::Dismissed { by: "Cole".into() };
        assert!(listed_in_panel(&active));
        assert!(
            listed_in_panel(&acked),
            "an acked alert stays in the list until the condition clears"
        );
        assert!(
            !listed_in_panel(&dismissed),
            "a dismissed alert leaves the pane the moment the button lands"
        );
    }

    /// TODO M4.9: `mark_allowed = false` (this connection has already seen
    /// a mark denial) must hide ack/dismiss on every row, even one that
    /// would otherwise be `ackable` (`Active`) — the affordance-gating
    /// heuristic overrides the lifecycle-based `ackable` computation, it
    /// doesn't just add to it.
    #[test]
    fn build_network_alert_rows_mark_denied_hides_ack_dismiss_on_every_row() {
        let wire = vec![wire_alert(
            1,
            mictrace_proto::AlertKind::Peak,
            2,
            mictrace_proto::AlertStatus::Active,
        )];
        let allowed =
            build_network_alert_rows(&wire, &wire_channels(), Some((0, 48_000)), true, true);
        assert!(allowed[0].ackable, "sanity: allowed when mark is granted");

        let denied =
            build_network_alert_rows(&wire, &wire_channels(), Some((0, 48_000)), false, true);
        assert!(
            !denied[0].ackable,
            "must hide ack/dismiss once mark is denied"
        );
    }

    /// TODO M4.21: with the server's audio stopped there is no clock. Rows
    /// still list (the mirror may carry alerts), with zero age rather than an
    /// age computed from an invented 1 Hz rate, and with their session-bound
    /// buttons disabled.
    #[test]
    fn build_network_alert_rows_without_a_clock_has_zero_age_and_disabled_actions() {
        let wire = vec![wire_alert(
            1,
            mictrace_proto::AlertKind::Peak,
            2,
            mictrace_proto::AlertStatus::Active,
        )];
        let rows = build_network_alert_rows(&wire, &wire_channels(), None, true, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].age, Duration::ZERO);
        assert!(!rows[0].actions_enabled);
        // Still ackable (not hidden): the button is drawn disabled.
        assert!(rows[0].ackable);
        let running =
            build_network_alert_rows(&wire, &wire_channels(), Some((0, 48_000)), true, true);
        assert!(running[0].actions_enabled);
    }

    #[test]
    fn age_from_samples_is_zero_at_a_zero_rate_and_unchanged_otherwise() {
        assert_eq!(age_from_samples(1_000_000, 0), Duration::ZERO);
        assert_eq!(age_from_samples(480_000, 48_000), Duration::from_secs(10));
    }
}
