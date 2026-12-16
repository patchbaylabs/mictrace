//! `ViewModel` layer (spec/05-desktop-ui.md §5.10): snapshots `mictrace-core`
//! project state + the engine's latest `MeterFrame`s at frame start, so
//! widgets render from that snapshot only and core locks are never held
//! across painting. Pure, egui-independent logic lives here so it's testable
//! without a UI context; `app.rs` only paints it.

use std::collections::HashMap;
use std::ops::Range;

use mictrace_core::groups::{self, Group, GroupColor};
use mictrace_core::project::ChannelEntry;
use mictrace_engine::decimate::{TimelinePoint, WaveformColumn};
use mictrace_engine::meters::MeterFrame;
use mictrace_engine::mixbus::ListenSelection;
use mictrace_engine::transport::TransportState;
use mictrace_server::engine_thread::{TransportSnapshot, CARD_WAVEFORM_COLUMNS};
use mictrace_server::net::client_session::ClientSessionState;

use crate::alerts_panel::AlertTint;

const FLOOR_DB: f32 = -120.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenState {
    None,
    Soloed,
    Multi,
}

/// An OSC focus pin (spec/03 §3.8, spec/05 §5.2, TODO M5.15) — `MictraceApp::
/// focus_pin`'s value half, painted by `channel_card::paint_focus_pin`.
/// Display-only, never touches `ListenState`/the listen selection.
#[derive(Debug, Clone, PartialEq)]
pub struct FocusPinState {
    /// The OSC `source` argument that requested this focus, or empty when
    /// none was given (spec/03 §3.8's `/mictrace/focus` args).
    pub source: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelCardVm {
    pub channel: u32,
    pub name: String,
    pub rms_db: f32,
    pub peak_db: f32,
    pub clip: bool,
    pub listen: ListenState,
    /// spec/05 §5.2: "alert states tint the whole card" — `None` when this
    /// channel has no open (non-`Cleared`) alert. See
    /// `crate::alerts_panel::card_tints` for how this is derived (one open
    /// alert per channel wins by severity when several kinds are open at
    /// once).
    pub alert_tint: Option<AlertTint>,
    /// Client mode only (TODO M4.8, spec/05 §5.2's design decision): the
    /// latest received `MeterBatch`'s server-clock timestamp is more than
    /// [`NETWORK_METERS_STALE_SECS`] behind the estimated server "now" —
    /// see [`network_meters_stale`]. Always `false` in server mode
    /// (`build_channel_cards`), where meters come straight off the live
    /// engine tick with nothing in between to go stale.
    pub stale: bool,
    /// Whether anything real feeds this card (spec/04 §Patch, spec/05 §5.2):
    /// a card with no patch entry, or one patched to an input the interface
    /// doesn't have, reads silence by construction, not because the mic is
    /// quiet. A display marker only — never an alert (no tint, sound or
    /// alert-list entry). Set by [`mark_unpatched`] (server) /
    /// [`mark_unpatched_network`] (client); the builders themselves leave it
    /// [`PatchState::Patched`].
    pub patch_state: PatchState,
    /// RF antenna A signal strength, dBm (spec/05 §5.2's card mock "RF A
    /// ▂▄▆", TODO M5.4) — `None` when this channel is unbound or no
    /// telemetry has ever arrived for it. Joined from the latest
    /// `mictrace_proto::TelemetryUpdate` whose `channel` matches this card
    /// ([`join_channel_telemetry`]) — never a fake `0`, per spec/05 §5.2's
    /// "unbound... reads as silence" rule extended to telemetry.
    pub rf_a_dbm: Option<i16>,
    /// RF antenna B signal strength, dBm — `None` both when unbound and
    /// when the bound receiver only reports a single antenna (diversity-less
    /// hardware) — see `mictrace_proto::TelemetryUpdate::rf_b_dbm`.
    pub rf_b_dbm: Option<i16>,
    /// Audio/RF quality, normalized 0-5 across protocols.
    ///
    /// No longer drawn on the card — see `channel_card::paint_telemetry`.
    /// It is still live and still feeds `alerts.rs`'s RF-correlation fusion
    /// (spec/08 §8.3), so this is not dead state.
    pub quality: Option<u8>,
    /// Which diversity antennas the bound receiver channel currently has
    /// selected (spec/05 §5.2), `None` for a family that doesn't report it
    /// or a channel that isn't bound.
    pub antennas: Option<mictrace_proto::Antennas>,
    /// Which telemetry layout this channel's receiver family uses. Resolved
    /// from the bound source's configured family; [`TelemetryProfile`]'s
    /// default for an unbound channel, which draws nothing either way.
    pub telemetry_profile: TelemetryProfile,
    /// Battery level, percent (spec/05 §5.2's "🔋 74%").
    pub battery: Option<u8>,
    /// Whether the bound receiver channel currently reports an RF carrier
    /// present — `None` when unbound (there is no receiver channel to ask).
    pub carrier: Option<bool>,
    /// This channel's group color (spec/04 §4.1's "color-inherit-from-
    /// group": a channel has no independent color, only its group's — spec/
    /// 05 §5.2's "group color on the edge + name chip"), `None` when
    /// ungrouped — the card paints no color edge at all, never a fake
    /// default swatch.
    pub group_color: Option<GroupColor>,
    /// spec/04 §4.2's tri-state mic-check mark (TODO M5.10), rendered as a
    /// small corner badge on the card in **both** modes (green = checked,
    /// amber = attention, nothing when unchecked) — the at-a-glance
    /// mic-check state outside the full §5.6 overlay. Collapsed to a plain
    /// three-way enum: the card badge has no use for `Checked`'s `by`/`at`.
    pub mic_check: CardMicCheck,
    /// The channel's actor display name (spec/05 §5.2), used to compute
    /// the initials placeholder shown whenever no headshot renders
    /// (`crate::card_photo::initials_for`) — `None` when the channel has
    /// no actor bound at all; `Some("")` when it has one but every field
    /// (including name) is still blank. Both reach `initials_for` the same
    /// way, which falls back to the channel `name` above rather than
    /// showing a blank card (mirrors `mictrace_core::actor::ActorProfile::
    /// is_empty`'s doc comment: "the card grid uses this to decide 'show
    /// the initials placeholder' vs. 'this channel has a real actor
    /// bound'").
    pub actor_name: Option<String>,
    /// The actor's role (spec/04 §4.1's `ActorProfile::role`) — what the
    /// card header leads with under `CardLabel::ActorRole`. Carried in both
    /// modes: unlike the headshot, a role is plain text that rides the wire
    /// on `ChannelSnapshot::actor`, so the toggle works identically on a
    /// client. `Some("")` for an actor who has one but left it blank —
    /// `card_title` treats that the same as absent.
    pub actor_role: Option<String>,
    /// The actor's headshot, relative to the project directory (spec/04
    /// §4.6's `ActorProfile::photo`) — resolved to an absolute,
    /// texture-cache-ready path by `app.rs` at paint time (it, not this
    /// pure view-model layer, owns `current_show_path`/the project
    /// directory). **Always `None` in client mode**
    /// (`build_network_channel_cards`): a client has no project directory;
    /// it uses [`photo_id`](Self::photo_id) instead.
    pub photo_relative: Option<String>,
    /// Client mode only (`None` in server mode): the server's opaque version
    /// id for this actor's headshot (`ActorProfileEntry::photo_id`). The
    /// card resolves it to pixels via the `ActorPhotos` store, requesting
    /// the image from the server the first time an id is seen — spec/05
    /// §5.2's client-mode card parity, extended to the photo overlay.
    pub photo_id: Option<u64>,
    /// spec/04 §4.1's `spare`: this channel is the actor's backup pack.
    /// Drives the card's SPARE badge and nothing else — a spare is never
    /// dimmed or de-emphasised.
    pub spare: bool,
}

/// [`ChannelCardVm::mic_check`]'s three-way badge state — spec/04 §4.2's
/// tri-state with `Checked`'s payload dropped (the badge only colors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardMicCheck {
    #[default]
    Unchecked,
    Checked,
    Attention,
}

impl CardMicCheck {
    /// From the core state ([`build_channel_cards`]'s server-mode input).
    pub fn from_core(state: &mictrace_core::mic_check::CheckState) -> Self {
        match state {
            mictrace_core::mic_check::CheckState::Unchecked => Self::Unchecked,
            mictrace_core::mic_check::CheckState::Checked { .. } => Self::Checked,
            mictrace_core::mic_check::CheckState::Attention => Self::Attention,
        }
    }

    /// From the wire state ([`build_network_channel_cards`]'s client-mode
    /// input). `proto::CheckState` is `#[non_exhaustive]`; a future variant
    /// this build predates reads as `Unchecked` — the badge never claims a
    /// state it can't interpret (same fallback as `mictrace_core::wire::
    /// mic_check_state_from_proto`).
    pub fn from_proto(state: &mictrace_proto::CheckState) -> Self {
        match state {
            mictrace_proto::CheckState::Unchecked => Self::Unchecked,
            mictrace_proto::CheckState::Checked { .. } => Self::Checked,
            mictrace_proto::CheckState::Attention => Self::Attention,
            _ => Self::Unchecked,
        }
    }
}

/// One channel's telemetry fields (spec/05 §5.2/§5.3, TODO M5.4), joined
/// against the active telemetry holder's latest snapshot — the single pure
/// join both [`build_channel_cards`] (server mode, `LatestTelemetry::
/// snapshot`) and [`build_network_channel_cards`] (client mode,
/// `NetworkTelemetry::snapshot`) run through, so a card's RF/battery/quality
/// row reads identically in both modes (spec/05 §5.2's client-mode card
/// parity, extended to telemetry the same way the rest of this module's
/// helpers already are). A `channel` unmatched by any update (unbound, or no
/// telemetry has ever arrived) reads as every field `None` — never a fake
/// zero (spec/05 §5.2 "unbound... reads as silence").
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ChannelTelemetryVm {
    pub rf_a_dbm: Option<i16>,
    pub rf_b_dbm: Option<i16>,
    pub quality: Option<u8>,
    pub antennas: Option<mictrace_proto::Antennas>,
    pub battery: Option<u8>,
    pub carrier: Option<bool>,
    pub profile: TelemetryProfile,
}

/// Which telemetry a receiver family actually reports, and therefore what
/// its card's telemetry strip draws (spec/05 §5.2).
///
/// The strip is one row and about 100 px wide at [`CardZoom::Normal`], so
/// it can't carry every field every family might report. It also must not
/// draw a field a family doesn't really have: the quality dots came off the
/// ULX-D card at X.47 precisely because that value was
/// `shure_slp::derive_quality` re-encoding the RF bar beside it, not
/// anything the receiver said.
///
/// So the layout is chosen per family rather than per available field.
/// A family gets a profile only once there is a capture proving what it
/// reports — [`TelemetryProfile::RfAndBattery`] is the honest default for
/// anything else, and adding a family means adding a variant here, not
/// loosening a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TelemetryProfile {
    /// RF level + battery only. The default for a family we have no capture
    /// for, and the real answer for Shure SLX-D (no antenna status, no
    /// quality) and Sennheiser EW-DX / Digital 6000.
    #[default]
    RfAndBattery,
    /// Shure ULX-D / QLX-D: RF + the diversity A/B antenna + battery.
    ///
    /// No quality dots. The receiver reports no quality property at all, so
    /// the only value available is derived from the same dBm the RF bar
    /// already shows.
    UlxdQlxd,
    /// Shure Axient Digital: RF A/B + a real 0-5 quality + the diversity
    /// antenna + battery.
    ///
    /// AD is the one family that reports quality itself. It arrives only in
    /// a `SAMPLE` frame, i.e. only when some other control system has push
    /// metering enabled (mictrace stopped enabling it at X.18), so the dots
    /// are drawn when the value is actually present rather than
    /// unconditionally. Unvalidated against hardware — no AD rig has been
    /// captured yet.
    Axient,
    /// The scripted demo source. Its quality is a value the script sets
    /// directly rather than an RF re-encoding, so the dots mean something
    /// here; it has no antennas to be diverse between.
    Mock,
}

impl TelemetryProfile {
    /// Whether this family's quality value is its own rather than derived
    /// from RF, and so worth drawing.
    pub fn shows_quality(self) -> bool {
        matches!(self, TelemetryProfile::Axient | TelemetryProfile::Mock)
    }

    /// Whether this family reports which diversity antenna is selected.
    pub fn shows_antennas(self) -> bool {
        matches!(self, TelemetryProfile::UlxdQlxd | TelemetryProfile::Axient)
    }

    /// The profile for a server-mode source config.
    pub fn from_core_kind(kind: &mictrace_core::telemetry_cfg::TelemetrySourceKind) -> Self {
        use mictrace_core::telemetry_cfg::{ShureSlpFamily, TelemetrySourceKind};
        match kind {
            TelemetrySourceKind::MockDemo { .. } => TelemetryProfile::Mock,
            TelemetrySourceKind::ShureSlp { family, .. } => match family {
                ShureSlpFamily::UlxQlx => TelemetryProfile::UlxdQlxd,
                ShureSlpFamily::Ad => TelemetryProfile::Axient,
                ShureSlpFamily::Slx => TelemetryProfile::RfAndBattery,
            },
            TelemetrySourceKind::SennheiserSsc { .. } => TelemetryProfile::RfAndBattery,
        }
    }

    /// The profile for a client-mode source entry off the wire. Mirrors
    /// [`TelemetryProfile::from_core_kind`] arm for arm, so a card looks the
    /// same in both modes (spec/05 §5.2's client-mode card parity).
    ///
    /// Unlike its core twin this needs a wildcard arm: `mictrace-proto`'s
    /// enums are `#[non_exhaustive]` for forward-compat, so adding a family
    /// to the core enum alone won't fail this match — it will quietly fall
    /// through to [`TelemetryProfile::RfAndBattery`]. That fallback is the
    /// safe direction (draw only what every receiver reports), but it is a
    /// fallback, not a guarantee: a new family needs an arm in *both*
    /// functions, and only the core one will tell you so.
    pub fn from_wire_kind(kind: &mictrace_proto::TelemetrySourceKind) -> Self {
        use mictrace_proto::{ShureSlpFamily, TelemetrySourceKind};
        match kind {
            TelemetrySourceKind::MockDemo { .. } => TelemetryProfile::Mock,
            TelemetrySourceKind::ShureSlp { family, .. } => match family {
                ShureSlpFamily::UlxQlx => TelemetryProfile::UlxdQlxd,
                ShureSlpFamily::Ad => TelemetryProfile::Axient,
                ShureSlpFamily::Slx => TelemetryProfile::RfAndBattery,
                _ => TelemetryProfile::RfAndBattery,
            },
            TelemetrySourceKind::SennheiserSsc { .. } => TelemetryProfile::RfAndBattery,
            _ => TelemetryProfile::RfAndBattery,
        }
    }
}

/// `source_id -> profile` for every configured source, server mode.
pub fn profiles_from_configs(
    sources: &[mictrace_core::telemetry_cfg::TelemetrySourceConfig],
) -> HashMap<String, TelemetryProfile> {
    sources
        .iter()
        .map(|s| {
            (
                s.source_id.clone(),
                TelemetryProfile::from_core_kind(&s.kind),
            )
        })
        .collect()
}

/// `source_id -> profile` for every source in a client's state mirror.
pub fn profiles_from_entries(
    sources: &[mictrace_proto::TelemetrySourceEntry],
) -> HashMap<String, TelemetryProfile> {
    sources
        .iter()
        .map(|s| {
            (
                s.source_id.clone(),
                TelemetryProfile::from_wire_kind(&s.kind),
            )
        })
        .collect()
}

impl ChannelCardVm {
    /// Whether this channel has *any* telemetry worth drawing a strip for.
    ///
    /// Drives `channel_card::paint_telemetry`'s choice between the strip and
    /// its faint "nothing is telling me about this channel" baseline, so
    /// spec/05 §5.2's rule holds: a receiver saying "no transmitter" and no
    /// receiver at all must never look alike.
    ///
    /// Asks what the strip will actually *draw*, not what happens to be
    /// populated — so the two optional indicators are checked against this
    /// channel's [`TelemetryProfile`], exactly as `paint_telemetry` does.
    ///
    /// Both halves matter. `quality` is populated on every family but only
    /// drawn on the ones that measure it, so a ULX-D channel whose sole
    /// telemetry was a derived quality value must not reserve the strip and
    /// then paint it empty. Equally, an Axient channel reporting only
    /// quality must not fall through to the unbound baseline.
    pub fn has_telemetry(&self) -> bool {
        let draws_quality = self.quality.is_some() && self.telemetry_profile.shows_quality();
        let draws_antennas = self.antennas.is_some() && self.telemetry_profile.shows_antennas();
        self.rf_a_dbm.is_some()
            || self.rf_b_dbm.is_some()
            || self.battery.is_some()
            || draws_quality
            || draws_antennas
    }
}

pub fn join_channel_telemetry(
    channel: u32,
    telemetry: &[mictrace_proto::TelemetryUpdate],
    profiles: &HashMap<String, TelemetryProfile>,
) -> ChannelTelemetryVm {
    let channel_id = channel as mictrace_proto::ChannelId;
    match telemetry.iter().find(|u| u.channel == Some(channel_id)) {
        Some(update) => ChannelTelemetryVm {
            rf_a_dbm: update.rf_a_dbm,
            rf_b_dbm: update.rf_b_dbm,
            quality: update.quality,
            antennas: update.antennas,
            battery: update.battery,
            carrier: Some(update.carrier),
            // A source polled but not in the config list can only be one
            // mid-removal; the default draws RF and battery, never a field
            // we'd be guessing at.
            profile: profiles.get(&update.source_id).copied().unwrap_or_default(),
        },
        None => ChannelTelemetryVm::default(),
    }
}

/// A card header's leading label, ahead of the channel name (spec/05
/// §5.2's "**actor-first** — techs think 'Anna's mic', not 'input 37'").
///
/// Falls back down a chain rather than ever rendering blank, since a card
/// with no header is unusable in a booth:
///
/// 1. the actor's name or role, per `label` — whichever the operator chose;
/// 2. **the other one**, if the chosen field is blank on this actor (an
///    actor entered as a name with no role must not produce an empty header
///    just because the grid is in Role mode);
/// 3. the channel index, for a channel with no actor at all — which is
///    exactly what every card showed before actors could be assigned.
pub fn card_lead_label(card: &ChannelCardVm, label: crate::card_photo::CardLabel) -> String {
    lead_label(
        card.actor_name.as_deref(),
        card.actor_role.as_deref(),
        card.channel,
        label,
    )
}

/// [`card_lead_label`]'s fallback chain over bare fields, so surfaces that
/// don't build a [`ChannelCardVm`] (Mic Check) lead with the same text.
pub fn lead_label(
    actor_name: Option<&str>,
    actor_role: Option<&str>,
    channel: u32,
    label: crate::card_photo::CardLabel,
) -> String {
    let name = actor_name.map(str::trim).unwrap_or("");
    let role = actor_role.map(str::trim).unwrap_or("");
    let (preferred, fallback) = match label {
        crate::card_photo::CardLabel::ActorName => (name, role),
        crate::card_photo::CardLabel::ActorRole => (role, name),
    };
    if !preferred.is_empty() {
        return preferred.to_string();
    }
    if !fallback.is_empty() {
        return fallback.to_string();
    }
    (channel + 1).to_string()
}

/// The card's full header line: [`card_lead_label`] joined to the channel's
/// own name — spec/05 §5.2's two halves, "the actor's name from the
/// library, the channel's name from the patch editor".
pub fn card_title(card: &ChannelCardVm, label: crate::card_photo::CardLabel) -> String {
    format!("{} — {}", card_lead_label(card, label), card.name)
}

/// Snapshots the channel grid: one card per configured channel, joined
/// against the latest meter frame for that channel (missing meters — e.g. an
/// unpatched channel — read as silence, never panic), this frame's
/// per-channel alert tint (M3.12, spec/05 §5.2), and its group color (spec/04
/// §4.1, TODO M5.9 — `None` when ungrouped).
///
/// `actor_library` resolves each channel's `actor_link` into the name and
/// headshot the card renders (spec/04 §4.1, TODO X.31) — this is where
/// spec/05 §5.2's "actor-first" card composes its two halves: the actor's
/// name from the library, the channel's own name from the patch editor.
// Eight, one per independent source of card state. Same
// `build_network_channel_cards` already carries below: bundling them into a
// params struct would just move the same list somewhere the borrow checker
// makes harder to assemble from separate `Mutex` guards.
#[allow(clippy::too_many_arguments)]
pub fn build_channel_cards(
    channels: &[ChannelEntry],
    meters: &[MeterFrame],
    selection: &ListenSelection,
    alert_tints: &HashMap<u32, AlertTint>,
    telemetry: &[mictrace_proto::TelemetryUpdate],
    telemetry_profiles: &HashMap<String, TelemetryProfile>,
    groups: &[Group],
    actor_library: &mictrace_core::actor::ActorLibrary,
) -> Vec<ChannelCardVm> {
    channels
        .iter()
        .map(|ch| {
            let meter = meters.iter().find(|m| m.channel == u32::from(ch.id));
            let listen = listen_state_for(selection, u32::from(ch.id));
            let tele = join_channel_telemetry(u32::from(ch.id), telemetry, telemetry_profiles);
            let group_color = groups::group_for_channel(groups, ch.id)
                .and_then(|gid| groups.iter().find(|g| g.id == gid))
                .map(|g| g.color);
            let actor = actor_library.profile_for(ch.actor_link);
            ChannelCardVm {
                channel: u32::from(ch.id),
                name: ch.name.clone(),
                rms_db: meter.map_or(FLOOR_DB, |m| m.rms_db),
                peak_db: meter.map_or(FLOOR_DB, |m| m.peak_db),
                clip: meter.is_some_and(|m| m.clip),
                listen,
                alert_tint: alert_tints.get(&u32::from(ch.id)).copied(),
                stale: false,
                patch_state: PatchState::Patched,
                rf_a_dbm: tele.rf_a_dbm,
                rf_b_dbm: tele.rf_b_dbm,
                quality: tele.quality,
                antennas: tele.antennas,
                telemetry_profile: tele.profile,
                group_color,
                battery: tele.battery,
                carrier: tele.carrier,
                mic_check: CardMicCheck::from_core(&ch.mic_check),
                actor_name: actor.map(|a| a.name.clone()),
                actor_role: actor.map(|a| a.role.clone()),
                photo_relative: actor.and_then(|a| a.photo.clone()),
                photo_id: None,
                spare: actor.is_some() && ch.spare,
            }
        })
        .collect()
}

/// spec/05 §5.2's client-mode design decision: a card's meters dim when the
/// latest received `MeterBatch`'s server-clock timestamp is more than this
/// many seconds behind the estimated server "now" (`ClockEstimator::
/// server_clock_now`) — a stalled/slow network link, or the connection
/// dropping without the UI having noticed yet. 1 s is generous relative to
/// the 30 Hz broadcast cadence (spec/03 §3.2) — a healthy link is never
/// more than a couple of frames behind — while still being fast enough
/// that an operator sees the dim within about a second of a real stall.
pub const NETWORK_METERS_STALE_SECS: f64 = 1.0;

/// How a card's patch entry relates to the device (see
/// [`ChannelCardVm::patch_state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchState {
    /// Patched (as far as this side can tell).
    Patched,
    /// No patch entry feeds the card.
    Unpatched,
    /// Patched to this 0-indexed device input, which the current interface
    /// doesn't have; the engine reads silence for it.
    MissingInput(u16),
}

impl PatchState {
    /// The text painted on the meter track, if any. 1-indexed, to match the
    /// Patch Editor's "Input N".
    pub fn label(self) -> Option<String> {
        match self {
            Self::Patched => None,
            Self::Unpatched => Some("UNPATCHED".to_string()),
            Self::MissingInput(input) => Some(format!("NO INPUT {}", u32::from(input) + 1)),
        }
    }
}

/// Server mode: sets every card's [`PatchState`] from the live patch.
/// `device_input_count` is the interface's input count
/// (`MictraceApp::patch_device_input_count`): an entry at or past it is
/// [`PatchState::MissingInput`].
pub fn mark_unpatched(
    cards: &mut [ChannelCardVm],
    patch: &mictrace_core::patch::Patch,
    device_input_count: u16,
) {
    for card in cards {
        card.patch_state = match u16::try_from(card.channel)
            .ok()
            .and_then(|channel| patch.input_for_channel(channel))
        {
            None => PatchState::Unpatched,
            Some(input) if input >= device_input_count => PatchState::MissingInput(input),
            Some(_) => PatchState::Patched,
        };
    }
}

/// Client mode: the same marker from the replicated patch table
/// (`StateSnapshot::patch`, kept current by `DeltaPayload::PatchChanged`).
/// Only [`PatchState::Unpatched`] is detectable here: the protocol doesn't
/// carry the server's device input count, and this machine's own audio device
/// is irrelevant to which inputs the server has.
pub fn mark_unpatched_network(cards: &mut [ChannelCardVm], patch: &[mictrace_proto::PatchEntry]) {
    for card in cards {
        card.patch_state = if patch.iter().any(|e| u32::from(e.channel) == card.channel) {
            PatchState::Patched
        } else {
            PatchState::Unpatched
        };
    }
}

/// Client-mode card meter staleness predicate (spec/05 §5.2's design
/// decision, see [`NETWORK_METERS_STALE_SECS`]): `true` when `meters_clock`
/// (the latest `MeterBatch`'s own server-clock timestamp) is more than the
/// threshold behind `estimated_server_now` (`ClockEstimator::
/// server_clock_now`, `None` before the first `Pong` ever lands — treated
/// as stale/unknown, same as a healthy-but-old reading, since there's no
/// basis yet to call anything fresh).
///
/// `sample_rate == 0` means the server's audio is stopped (spec/03 §3.3,
/// `Welcome::audio_running = false`): no meters are coming, so nothing can be
/// late and the answer is `false`, never a threshold computed from an
/// invented rate.
pub fn network_meters_stale(
    meters_clock: u64,
    estimated_server_now: Option<u64>,
    sample_rate: u32,
) -> bool {
    if sample_rate == 0 {
        return false;
    }
    let Some(now) = estimated_server_now else {
        return true;
    };
    let threshold = (NETWORK_METERS_STALE_SECS * f64::from(sample_rate)) as u64;
    now.saturating_sub(meters_clock) > threshold
}

/// **The** client-mode audio gate (spec/03 §3.7 "Audio stop/start is not a
/// disconnect", TODO M4.21): the server's sample rate, but only while the
/// client is `Connected` to a server whose audio is running (and the rate is
/// nonzero). Every client-side computation that converts samples to time
/// takes its rate from here, so a stopped server (`sample_rate: 0`) yields
/// `None` and nothing divides by, multiplies by or invents a rate. Not
/// connected at all is also `None`.
pub fn client_audio_rate(state: Option<&ClientSessionState>) -> Option<u32> {
    match state {
        Some(ClientSessionState::Connected {
            sample_rate,
            audio_running: true,
            ..
        }) if *sample_rate > 0 => Some(*sample_rate),
        _ => None,
    }
}

/// `true` while the client is `Connected` and the server reports its audio as
/// stopped — the calm "Audio not running on server" state. Distinct from
/// "no audio rate" ([`client_audio_rate`]), which is also `None` while
/// connecting or reconnecting: a reconnecting client queues commands and
/// keeps its controls as they were; only a *connected, stopped* one disables
/// the session-bound ones.
pub fn client_audio_stopped(state: Option<&ClientSessionState>) -> bool {
    matches!(
        state,
        Some(ClientSessionState::Connected {
            audio_running: false,
            ..
        })
    )
}

/// Whether `command` needs a server audio session (spec/03 §3.3 "Commands
/// with no audio session"): the server drops these while audio is stopped, so
/// a client holding no session must not send them (TODO M4.21).
pub fn is_session_bound_command(command: &mictrace_proto::Command) -> bool {
    use mictrace_proto::Command;
    matches!(
        command,
        Command::Listen(_)
            | Command::Transport(_)
            | Command::RequestReplay { .. }
            | Command::MarkFault { .. }
            | Command::AckAlert { .. }
    )
}

/// The rate client-mode displays use to estimate the server clock (card
/// staleness, alert ages): [`client_audio_rate`]'s rate while running, `None`
/// while `Connected` to a stopped server (nothing is stale, nothing has an
/// age), and the historical 48 kHz placeholder while *not* connected
/// (connecting, reconnecting) — there the last estimate still ages, so a
/// dropped link keeps reading stale. The placeholder never applies to a
/// stopped server.
pub fn client_display_rate(state: Option<&ClientSessionState>) -> Option<u32> {
    if client_audio_stopped(state) {
        return None;
    }
    Some(client_audio_rate(state).unwrap_or(48_000))
}

/// Which client-mode controls are offered right now, a pure function of the
/// connection/audio state and the M4.9 mark-denial heuristic (TODO M4.21).
/// A `false` field means the control is shown disabled (`add_enabled_ui`),
/// never hidden, and its keyboard shortcut is inert.
///
/// State-editing controls (channel/actor edits, mic check, notes, groups,
/// receiver bindings) are not listed: they work with no audio session
/// (spec/03 §3.3) and stay enabled whatever these say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientControls {
    /// Solo/listen selection (`Command::Listen`): card clicks, Solo mode,
    /// solo keys, "▶ replay" jumps.
    pub listen: bool,
    /// Transport strip and Timeline scrub (`Command::Transport`).
    pub transport: bool,
    /// Replay export (`Command::RequestReplay`).
    pub replay_export: bool,
    /// Create a mark (`Command::MarkFault`).
    pub mark: bool,
    /// Alert Ack/Dismiss/Ack all (`Command::AckAlert`).
    pub ack: bool,
}

/// See [`ClientControls`]. `connected` is "the session is in `Connected`";
/// while it is not, listen/ack/mark stay as they were (commands queue until
/// the link is back, `ClientSession::send_command`), and transport/export
/// are off because they need a live connection to act on. `mark_allowed` is
/// `DenialState::mark_allowed()` (it gates mark and ack alike, as it did
/// before M4.21).
pub fn client_controls(connected: bool, audio_running: bool, mark_allowed: bool) -> ClientControls {
    let stopped = connected && !audio_running;
    ClientControls {
        listen: !stopped,
        transport: connected && audio_running,
        replay_export: connected && audio_running,
        mark: !stopped && mark_allowed,
        ack: !stopped && mark_allowed,
    }
}

/// Client-mode channel grid (TODO M4.8, spec/05 §5.2's client-mode design
/// decision): one card per channel in the mirror's `StateSnapshot`, joined
/// against the latest received `MeterBatch` (`None` — no batch has ever
/// arrived yet — reads as silence and stale, same "missing data never
/// panics" convention [`build_channel_cards`] follows for an unpatched
/// server-mode channel) and this frame's alert tints
/// (`alerts_panel::network_card_tints`, built from the mirror's own
/// `StateSnapshot::alerts`). `selection` is the *client's own* locally
/// chosen listen selection (spec/05 §5.2's design decision: "the accent
/// ring reflects the locally-chosen selection... kept locally, not shared
/// state") — never the server's, and never round-tripped through a
/// `Command::Listen` echo (spec/03's `Command::Listen` has no corresponding
/// broadcast `Event`, `client_session::dispatch_listen`'s own doc comment).
#[allow(clippy::too_many_arguments)]
pub fn build_network_channel_cards(
    channels: &[mictrace_proto::ChannelSnapshot],
    meters: Option<&mictrace_server::net::client_audio::MetersSnapshot>,
    estimated_server_now: Option<u64>,
    audio_rate: Option<u32>,
    selection: &ListenSelection,
    alert_tints: &HashMap<u32, AlertTint>,
    telemetry: &[mictrace_proto::TelemetryUpdate],
    telemetry_profiles: &HashMap<String, TelemetryProfile>,
    groups: &[mictrace_proto::GroupEntry],
) -> Vec<ChannelCardVm> {
    channels
        .iter()
        .map(|ch| {
            let channel = u32::from(ch.id);
            let frame = meters
                .and_then(|snapshot| snapshot.batch.frames.iter().find(|f| f.channel == ch.id));
            let listen = listen_state_for(selection, channel);
            // `audio_rate` is [`client_display_rate`]: `None` while the
            // server's audio is stopped, when nothing is stale — there is
            // simply no audio (TODO M4.21).
            let stale = match (audio_rate, meters) {
                (None, _) => false,
                (Some(rate), Some(snapshot)) => {
                    network_meters_stale(snapshot.clock, estimated_server_now, rate)
                }
                (Some(_), None) => true,
            };
            let tele = join_channel_telemetry(channel, telemetry, telemetry_profiles);
            let group_color = groups
                .iter()
                .find(|g| g.members.contains(&ch.id))
                .map(|g| GroupColor::new(g.color.r, g.color.g, g.color.b, g.color.a));
            ChannelCardVm {
                channel,
                name: ch.name.clone(),
                rms_db: frame.map_or(FLOOR_DB, |f| f.rms_db),
                peak_db: frame.map_or(FLOOR_DB, |f| f.peak_db),
                clip: frame.is_some_and(|f| f.clip),
                listen,
                alert_tint: alert_tints.get(&channel).copied(),
                stale,
                patch_state: PatchState::Patched,
                rf_a_dbm: tele.rf_a_dbm,
                rf_b_dbm: tele.rf_b_dbm,
                quality: tele.quality,
                antennas: tele.antennas,
                telemetry_profile: tele.profile,
                group_color,
                battery: tele.battery,
                carrier: tele.carrier,
                mic_check: CardMicCheck::from_proto(&ch.mic_check),
                actor_name: ch.actor.as_ref().map(|a| a.name.clone()),
                actor_role: ch.actor.as_ref().map(|a| a.role.clone()),
                // No project directory client-side -- the card fetches by
                // id instead (`ChannelCardVm::photo_id`'s doc comment).
                photo_relative: None,
                photo_id: ch.actor.as_ref().and_then(|a| a.photo_id),
                spare: ch.actor.is_some() && ch.spare,
            }
        })
        .collect()
}

/// `mictrace_engine::mixbus::ListenSelection` -> its wire mirror
/// (`mictrace_proto::ListenSelection`) — what the client-mode grid's
/// solo/multi-listen clicks actually send over the wire as
/// `Command::Listen` (TODO M4.8, spec/05 §5.2's "solo/multi-listen clicks
/// send `Command::Listen`"). The engine type's `u32` channel indices narrow
/// to the wire's `u16` `ChannelId` — lossless at the spec's <=128-channel
/// ceiling, same narrowing `mictrace_proto::types::ListenSelection`'s own
/// doc comment already documents for the reverse direction (server-side).
pub fn listen_selection_to_wire(selection: &ListenSelection) -> mictrace_proto::ListenSelection {
    match selection {
        ListenSelection::None => mictrace_proto::ListenSelection::None,
        ListenSelection::Solo(channel) => mictrace_proto::ListenSelection::Solo(*channel as u16),
        ListenSelection::Multi(trims) => mictrace_proto::ListenSelection::Multi(
            trims
                .iter()
                .map(|(channel, trim)| (*channel as u16, *trim))
                .collect(),
        ),
    }
}

/// A silent, no-fault [`TimelinePoint`] — what a rebuilt window position
/// with no received `TimelineRow` reads as in
/// [`timeline_points_from_network`]: a young connection/reconnection
/// hasn't received that far back yet, or a 1 Hz `TimelineBatch` datagram
/// was lost. Mirrors `mictrace_server::engine_thread::LatestTimeline`'s own
/// `SILENT_TIMELINE_POINT` (`pub(crate)` to that crate, so spelled out
/// locally here rather than reused) — same `FLOOR_DB`/`0.0` convention.
const SILENT_TIMELINE_POINT: TimelinePoint = TimelinePoint {
    rms_db: FLOOR_DB,
    peak_db: FLOOR_DB,
    fd_score: 0.0,
};

/// Re-shapes client-mode's received timeline rows
/// (`mictrace_server::net::client_audio::TimelineRow`, wire-typed) into a
/// **fixed, index-aligned** window of the engine's own [`TimelinePoint`]
/// shape, so client-mode's FD sparkline plots on the exact same time scale
/// server mode's `LatestTimeline::snapshot_channel` does before either goes
/// through [`fd_amplitudes`] (spec/05 §5.2's "client-mode card parity" —
/// see TODO M4.11's root-cause writeup). `rows` need not be sorted or
/// gap-free; only the highest `index` present matters. Always produces
/// exactly `TIMELINE_RING_LEN` points, oldest first (right edge = now):
/// `end` = the newest row's `index + 1` (0 if `rows` is empty), the window
/// spans absolute indices `end - TIMELINE_RING_LEN..end`, each received row
/// is placed at its index's position within that window, and every
/// position with no matching row — including the young-session left pad
/// and any lost-datagram gap — reads as [`SILENT_TIMELINE_POINT`]. A row
/// whose index falls outside `[start, end)` (stale duplicate, or simply
/// impossible given `NetworkTimeline`'s own bound) is ignored rather than
/// panicking. `out` is cleared and refilled — same reused-output-buffer
/// convention every other decimation helper in this module follows.
pub fn timeline_points_from_network(
    rows: &[mictrace_server::net::client_audio::TimelineRow],
    out: &mut Vec<TimelinePoint>,
) {
    use mictrace_server::net::client_audio::TIMELINE_RING_LEN;
    timeline_points_from_network_windowed(rows, TIMELINE_RING_LEN, out);
}

/// [`timeline_points_from_network`], generalized to an arbitrary window
/// width in points rather than the card's fixed [`TIMELINE_RING_LEN`] — the
/// client-mode Timeline Window's FD lane (spec/05 §5.3, TODO M4.14) needs
/// the session's *actual* configured replay window (`Event::ReplayConfig`'s
/// `window_secs`, one point per second at the 1 Hz timeline cadence — spec/03
/// §3.2), not the card's shorter fixed view. `ring_len` should match
/// `NetworkTimeline`'s own currently-configured capacity
/// (`NetworkTimeline::resize`'s doc comment) so every row the ring could
/// possibly still hold has a slot to land in.
pub fn timeline_points_from_network_windowed(
    rows: &[mictrace_server::net::client_audio::TimelineRow],
    ring_len: usize,
    out: &mut Vec<TimelinePoint>,
) {
    let ring_len_u64 = ring_len.max(1) as u64;

    out.clear();
    out.resize(ring_len.max(1), SILENT_TIMELINE_POINT);

    let Some(end) = rows.iter().map(|row| row.index + 1).max() else {
        return;
    };
    let ring_len = ring_len_u64;
    for row in rows {
        // `age` = how many indices behind `end` (the just-past-newest
        // index) this row is: 1 for the newest row itself, up to
        // `ring_len` for the oldest row the window still holds. Working
        // from `end` backward (rather than a `start = end - ring_len`
        // that would underflow for a young session where `end <
        // ring_len`) keeps the newest row pinned to the window's right
        // edge — position `ring_len - 1` — regardless of how young the
        // window is; positions below `ring_len - end` then simply never
        // get written and stay the left-padding silent default.
        if row.index >= end {
            continue; // out-of-window / not-yet-newest: ignore rather than panic.
        }
        let age = end - row.index;
        if age > ring_len {
            continue; // older than the window: ignore rather than panic.
        }
        let pos = (ring_len - age) as usize;
        out[pos] = TimelinePoint {
            rms_db: row.point.rms_db,
            peak_db: row.point.peak_db,
            fd_score: row.point.fd_score,
        };
    }
}

/// The card's ~60 s view of a waveform snapshot (spec/05 §5.2 "Window ≈ last
/// 60 s"): the newest [`CARD_WAVEFORM_COLUMNS`] columns, or the whole slice
/// when it's shorter. Both card paint paths — server mode's `LatestWaveforms`
/// snapshot and client mode's `NetworkWaveforms` one — must slice through
/// this one helper before [`card_waveform_amplitudes`]: both rings are sized
/// to the session's full replay window (server since M2.2's
/// `--replay-seconds`, client since M4.14's `ReplayConfig` resize), so
/// feeding an unsliced snapshot silently time-zooms that mode's card out
/// relative to the other's — the exact misreading spec/05 §5.2's client-mode
/// card parity block forbids. This bug shipped twice from the two call sites
/// slicing independently (caught server-side at M4.12 review, reintroduced
/// client-side by M4.14's resize) — hence one shared definition.
pub fn card_window(columns: &[WaveformColumn]) -> &[WaveformColumn] {
    &columns[columns.len().saturating_sub(CARD_WAVEFORM_COLUMNS)..]
}

/// Re-decimates the engine's signed min/max waveform columns to the card's
/// pixel width (spec/05 §5.2): unipolar `max(|min|, |max|)` per column — the
/// card's half-waveform rendering choice; the engine keeps the signed pair —
/// then the *max* over each pixel's bucket of columns, so a short transient
/// survives shrinking rather than being averaged flat. `out` is cleared and
/// refilled with exactly `width_px` amplitudes, oldest first (right edge =
/// now); reusing one buffer across cards keeps painting allocation-free per
/// frame once its capacity settles. When `width_px` exceeds the column count
/// each column just spans several pixels; empty input yields all zeros — the
/// spec's "flat when silent" baseline.
pub fn card_waveform_amplitudes(columns: &[WaveformColumn], width_px: usize, out: &mut Vec<f32>) {
    out.clear();
    if columns.is_empty() {
        out.resize(width_px, 0.0);
        return;
    }
    let n = columns.len();
    for px in 0..width_px {
        // Bucket [lo, hi): at least one column, never past the end.
        let lo = px * n / width_px;
        let hi = ((px + 1) * n / width_px).max(lo + 1).min(n);
        let mut amp = 0.0f32;
        for column in &columns[lo..hi] {
            amp = amp.max(column.min.abs().max(column.max.abs()));
        }
        out.push(amp);
    }
}

/// Re-decimates the engine's signed min/max waveform columns to a scrub
/// window's pixel width, keeping the sign (spec/05 §5.3's per-channel scrub
/// window mirrors the waveform above/below a center baseline — unlike the
/// card's collapsed-to-unipolar half-waveform, M2.6).
/// Bucketing is otherwise identical to [`card_waveform_amplitudes`]: each
/// pixel takes the *extremes* over its bucket of columns (`min` of mins,
/// `max` of maxes) so a short transient survives shrinking, `out` is
/// cleared and refilled with exactly `width_px` pairs oldest-first (right
/// edge = now, so reusing one buffer across repaints stays allocation-free
/// once its capacity settles), and empty input yields all-zero (flat)
/// pairs.
pub fn scrub_window_amplitudes(
    columns: &[WaveformColumn],
    width_px: usize,
    out: &mut Vec<(f32, f32)>,
) {
    out.clear();
    if columns.is_empty() {
        out.resize(width_px, (0.0, 0.0));
        return;
    }
    let n = columns.len();
    for px in 0..width_px {
        // Bucket [lo, hi): at least one column, never past the end.
        let lo = px * n / width_px;
        let hi = ((px + 1) * n / width_px).max(lo + 1).min(n);
        let mut lo_amp = 0.0f32;
        let mut hi_amp = 0.0f32;
        for column in &columns[lo..hi] {
            lo_amp = lo_amp.min(column.min);
            hi_amp = hi_amp.max(column.max);
        }
        out.push((lo_amp, hi_amp));
    }
}

/// What a transport readout paints (spec/05 §5.4's strip; M2's later
/// resolution moved the interactive scrub bar into per-channel waveform
/// windows — spec/05 §5.3 — and kept only this minimal LIVE/REPLAY +
/// cursor-time readout on the main screen). Pure data derived from one
/// `TransportSnapshot`, so the readout's state and every scrub window's
/// geometry are testable without a UI.
#[derive(Debug, Clone, PartialEq)]
pub struct TransportStripVm {
    /// Prominently amber while this is set (§5.4).
    pub in_replay: bool,
    /// Whether the replay cursor is advancing; always `false` while live.
    pub playing: bool,
    /// "LIVE", or "-MM:SS.T" behind now (§5.4's `-02:31.4` readout).
    pub cursor_label: String,
    /// Cursor position across a scrub window of `window_secs` ending at
    /// `live_edge`: 0 = the left edge (`window_secs` ago), 1 = the right
    /// edge (now). Live pins to 1; cursors older than the window clamp to
    /// 0. Used by each per-channel waveform window's own scrub geometry —
    /// the main-screen readout doesn't paint a bar, but the value is
    /// cheap to compute either way.
    pub cursor_fraction: f32,
    /// How much of the window, right-aligned, holds recorded audio — a
    /// session younger than `window_secs` hasn't filled it yet, and a scrub
    /// window shows the unrecorded left part dimmed.
    pub recorded_fraction: f32,
}

/// Samples spanned by a `window_secs`-long scrub window (never 0, so
/// fractions are safe). Every caller passes the session's actual configured
/// replay window (M2.2's `--replay-seconds`), not a hardcoded default, so a
/// scrub window always covers exactly what its channel's replay ring holds.
///
/// The `.max(1)` is only a divide-by-zero guard for a zero window; a zero
/// `sample_rate` (audio stopped) never reaches it from the client UI, and
/// every public caller below returns early for it rather than computing a
/// window out of nothing.
fn scrub_window_samples(sample_rate: u32, window_secs: u64) -> u64 {
    (window_secs * u64::from(sample_rate)).max(1)
}

/// Formats "how far behind now" for the strip: `-MM:SS.T` (§5.4). `pub`
/// (rather than the module-private helper it started as) so the Timeline
/// window's crosshair readout (spec/05 §5.3, M3.13) can format an arbitrary
/// hovered instant with the exact same convention the transport strip
/// already uses for the replay cursor.
pub fn behind_label(behind_samples: u64, sample_rate: u32) -> String {
    // No rate (audio stopped): there is no elapsed time to state.
    if sample_rate == 0 {
        return "--:--".to_string();
    }
    let behind_secs = behind_samples as f64 / f64::from(sample_rate);
    format!(
        "-{:02}:{:04.1}",
        (behind_secs / 60.0) as u64,
        behind_secs % 60.0
    )
}

/// Linear amplitude (nominal `0.0..=1.0`) to dBFS, floored like every other
/// meter in this codebase (`mictrace_engine::meters`'s convention — that
/// crate's own `linear_to_db` is `pub(crate)`, so the Timeline window's
/// crosshair/feature-sampling paths (spec/05 §5.3, M3.13) mirror the same
/// floor-and-log10 shape here rather than reaching into engine internals).
pub(crate) fn amplitude_to_db(x: f32) -> f32 {
    if x <= 0.0 {
        return FLOOR_DB;
    }
    (20.0 * x.log10()).max(FLOOR_DB)
}

/// Derives a transport readout's view model from the tick thread's latest
/// snapshot. All positions are absolute sample times on the engine-start
/// clock (spec/02 §2.3); the window's right edge is always `live_edge` = now.
pub fn build_transport_strip(
    snapshot: TransportSnapshot,
    sample_rate: u32,
    window_secs: u64,
) -> TransportStripVm {
    // Audio stopped (`sample_rate == 0`): nothing to scrub. An idle strip, not
    // "LIVE" — nothing is live.
    if sample_rate == 0 {
        return TransportStripVm {
            in_replay: false,
            playing: false,
            cursor_label: "--:--".to_string(),
            cursor_fraction: 1.0,
            recorded_fraction: 0.0,
        };
    }
    let window = scrub_window_samples(sample_rate, window_secs);
    let recorded_fraction = (snapshot.live_edge.min(window) as f64 / window as f64) as f32;
    match snapshot.state {
        TransportState::Live => TransportStripVm {
            in_replay: false,
            playing: false,
            cursor_label: "LIVE".to_string(),
            cursor_fraction: 1.0,
            recorded_fraction,
        },
        TransportState::Replay { cursor, playing } => {
            let behind = snapshot.live_edge.saturating_sub(cursor);
            TransportStripVm {
                in_replay: true,
                playing,
                cursor_label: behind_label(behind, sample_rate),
                cursor_fraction: (1.0 - behind as f64 / window as f64).max(0.0) as f32,
                recorded_fraction,
            }
        }
    }
}

/// Maps a click/drag at `fraction` (0 = left edge, 1 = right edge) of a
/// `window_secs`-long scrub window to the absolute sample time to seek to.
/// The inverse of [`TransportStripVm::cursor_fraction`]; saturates at sample
/// 0 for a young session (the engine's `Seek` additionally clamps to the
/// live edge, and a seek older than the ring just plays silence until
/// surviving audio — spec/02 §2.3).
pub fn scrub_seek_sample(fraction: f32, live_edge: u64, sample_rate: u32, window_secs: u64) -> u64 {
    if sample_rate == 0 {
        return live_edge;
    }
    let window = scrub_window_samples(sample_rate, window_secs);
    let behind = ((1.0 - f64::from(fraction.clamp(0.0, 1.0))) * window as f64).round() as u64;
    live_edge.saturating_sub(behind)
}

/// The absolute sample range one export covers for the *current* transport
/// state (§2.3's range rule: replay is cursor→now, live is the whole
/// retained window). Used by the per-channel waveform window's own Export
/// (Save-As) button — the one remaining export path since the main
/// screen's whole-selection `E` shortcut was removed (it had no visible
/// button and duplicated this same rule across multiple channels at once).
pub fn export_range(snapshot: TransportSnapshot, sample_rate: u32, window_secs: u64) -> Range<u64> {
    if sample_rate == 0 {
        // Audio stopped: nothing retained to export.
        return snapshot.live_edge..snapshot.live_edge;
    }
    match snapshot.state {
        TransportState::Replay { cursor, .. } => cursor..snapshot.live_edge,
        TransportState::Live => {
            snapshot
                .live_edge
                .saturating_sub(scrub_window_samples(sample_rate, window_secs))
                ..snapshot.live_edge
        }
    }
}

/// Maps a Timeline window's drag-select gesture (spec/05 §5.3: "drag-select =
/// export range to WAV or Mark as fault") to an absolute sample range, using
/// the exact same fraction→sample mapping [`scrub_seek_sample`] uses for a
/// plain click — the two edges are just two independent calls to it, sorted
/// so the caller never has to care which direction the drag ran. A drag that
/// collapses to (or crosses) a single point yields an empty range (`start ==
/// end`), which every downstream consumer (export, mark-creation) already
/// rejects rather than silently producing a zero-length WAV/mark.
pub fn drag_select_range(
    start_frac: f32,
    end_frac: f32,
    live_edge: u64,
    sample_rate: u32,
    window_secs: u64,
) -> Range<u64> {
    let a = scrub_seek_sample(start_frac, live_edge, sample_rate, window_secs);
    let b = scrub_seek_sample(end_frac, live_edge, sample_rate, window_secs);
    a.min(b)..a.max(b)
}

/// Whether an event at `at` still falls inside the Timeline window. Markers
/// older than the window are skipped rather than left to
/// [`marker_fraction`]'s clamp, which would pin them to the left edge as if
/// they had just happened there.
pub fn marker_in_window(at: u64, live_edge: u64, sample_rate: u32, window_secs: u64) -> bool {
    sample_rate == 0
        || live_edge.saturating_sub(at) <= scrub_window_samples(sample_rate, window_secs)
}

/// Where an arbitrary absolute sample time `at` falls across a
/// `window_secs`-long scrub window ending at `live_edge` — the same 0=left/
/// 1=right convention as [`TransportStripVm::cursor_fraction`], generalized
/// to any instant rather than just the current replay cursor. Used to place
/// alert/marked-event marker pins (spec/05 §5.3: "alert markers pinned" on
/// the level lane, marked events "render as their own markers alongside
/// alert markers") at the correct x-position in an open Timeline window.
/// Clamped to `0.0..=1.0`: an event older than the window pins to the left
/// edge rather than going negative.
pub fn marker_fraction(at: u64, live_edge: u64, sample_rate: u32, window_secs: u64) -> f32 {
    // No window while audio is stopped; pin to the right ("now") edge.
    if sample_rate == 0 {
        return 1.0;
    }
    let window = scrub_window_samples(sample_rate, window_secs);
    let behind = live_edge.saturating_sub(at);
    (1.0 - behind as f64 / window as f64).clamp(0.0, 1.0) as f32
}

/// Re-decimates the engine's 1 Hz timeline series to a pixel width — the
/// FD-score analog of [`card_waveform_amplitudes`]/[`scrub_window_amplitudes`]
/// (spec/05 §5.2's card FD sparkline, §5.3's FD lane, TODO M3.15): each
/// pixel's bucket of points takes the *max* `fd_score` seen in it, so a
/// brief fault survives shrinking to card/lane width rather than being
/// averaged toward normal — the same "worst case survives" choice
/// [`TimelinePoint::fd_score`] itself already makes one decimation stage
/// earlier, and the same one [`card_waveform_amplitudes`] makes for level.
/// `out` is cleared and refilled with exactly `width_px` values in
/// `0.0..=100.0`, oldest first (right edge = now); reusing one buffer
/// across cards/lanes keeps painting allocation-free per frame once its
/// capacity settles. Empty input yields all zeros — no fault, flat baseline.
pub fn fd_amplitudes(points: &[TimelinePoint], width_px: usize, out: &mut Vec<f32>) {
    out.clear();
    if points.is_empty() {
        out.resize(width_px, 0.0);
        return;
    }
    let n = points.len();
    for px in 0..width_px {
        // Bucket [lo, hi): at least one point, never past the end.
        let lo = px * n / width_px;
        let hi = ((px + 1) * n / width_px).max(lo + 1).min(n);
        let mut amp = 0.0f32;
        for point in &points[lo..hi] {
            amp = amp.max(point.fd_score);
        }
        out.push(amp);
    }
}

/// Where the FD alert threshold (spec/04 §4.3's `AlertThresholds::fd_score`,
/// `0..=100`) sits on the FD lane's 0-100 area chart (spec/05 §5.3): 0.0 =
/// the lane's bottom (score 0), 1.0 = the top (score 100). Its own tiny
/// function (rather than inlined at each call site) so the one arithmetic
/// fact — the FD lane is a fixed 0-100 scale, unlike the level lane's dBFS
/// scale — is asserted once and is unit-testable without an egui context.
pub fn fd_score_fraction(threshold: u8) -> f32 {
    (f32::from(threshold) / 100.0).clamp(0.0, 1.0)
}

/// spec/05 §5.3: "hover = crosshair with values at that instant" over the
/// stacked, time-aligned lanes — so one readout covers both the level lane
/// (waveform columns, M2) and the FD lane (1 Hz score series, TODO M3.15)
/// at whatever fraction the pointer is hovering. `level_db`/`fd_score` are
/// `None` only when that series has no data at all yet (e.g. a brand-new
/// session with zero columns/points), never as a result of an out-of-range
/// fraction (which clamps like every other fraction in this module).
#[derive(Debug, Clone, PartialEq)]
pub struct CrosshairReadout {
    /// `-MM:SS.T` behind now, same convention as [`TransportStripVm::cursor_label`].
    pub time_label: String,
    pub level_db: Option<f32>,
    /// `0.0..=100.0`, same scale as [`TimelinePoint::fd_score`]/[`fd_amplitudes`].
    pub fd_score: Option<f32>,
}

pub fn crosshair_at(
    fraction: f32,
    columns: &[WaveformColumn],
    fd_points: &[TimelinePoint],
    live_edge: u64,
    sample_rate: u32,
    window_secs: u64,
) -> CrosshairReadout {
    let fraction = fraction.clamp(0.0, 1.0);
    let sample = scrub_seek_sample(fraction, live_edge, sample_rate, window_secs);
    let behind = live_edge.saturating_sub(sample);
    let level_db = if columns.is_empty() {
        None
    } else {
        let idx = ((fraction * columns.len() as f32) as usize).min(columns.len() - 1);
        let column = columns[idx];
        Some(amplitude_to_db(column.min.abs().max(column.max.abs())))
    };
    let fd_score = if fd_points.is_empty() {
        None
    } else {
        let idx = ((fraction * fd_points.len() as f32) as usize).min(fd_points.len() - 1);
        Some(fd_points[idx].fd_score)
    };
    CrosshairReadout {
        time_label: behind_label(behind, sample_rate),
        level_db,
        fd_score,
    }
}

/// Which listen ring a card wears (spec/05 §5.2): amber [`ListenState::
/// Soloed`] when this channel is the whole selection, green
/// [`ListenState::Multi`] when it's one member of a sum.
///
/// Shared by [`build_channel_cards`] and [`build_network_channel_cards`]
/// rather than inlined in each: spec/05 §5.2's client-mode parity rule is
/// that "a card must look the same on every screen in the booth", and two
/// copies of this match are two places for server and client mode to drift
/// apart.
fn listen_state_for(selection: &ListenSelection, channel: u32) -> ListenState {
    match selection {
        ListenSelection::Solo(c) if *c == channel => ListenState::Soloed,
        ListenSelection::Multi(trims) if trims.contains_key(&channel) => ListenState::Multi,
        _ => ListenState::None,
    }
}

/// Collapses a multi-listen trim map to the narrowest [`ListenSelection`]
/// that describes the same audio, so the card ring colour is a function of
/// *what the operator hears* and nothing else (spec/05 §5.2's amber solo
/// ring vs. `ACCENT_MULTI`'s "one member of a sum"): empty → `None`, a lone
/// member at unity → `Solo`, anything else → `Multi`.
///
/// Without this, `Multi` was sticky — whittling a mix back down to one
/// channel left `Multi({ch: 1.0})`, which sounds identical to `Solo(ch)`
/// through [`mictrace_engine::mixbus::mix`] but paints a green ring, while
/// the *same* audible state reached via the keyboard's `ToggleSoloFocused`
/// or a scrub window's `SoloChannel` painted amber. The ring was reporting
/// selection history rather than the one question it exists to answer.
///
/// The unity check is deliberate: `Multi` carries a per-channel trim that
/// `Solo` has no field for, so a lone member at anything other than 1.0
/// stays `Multi` rather than being silently promoted to unity gain. Nothing
/// in the desktop UI sets a non-unity trim today ([`apply_card_click`]
/// inserts 1.0), but the wire type round-trips them (spec/03 §3.2) and
/// collapsing one would be an audible change made by a colour-consistency
/// fix, which is not a trade this function is allowed to make.
fn normalize_multi(trims: HashMap<u32, f32>) -> ListenSelection {
    if trims.is_empty() {
        return ListenSelection::None;
    }
    let lone_unity_member = trims
        .iter()
        .find(|(_, &trim)| trim == 1.0)
        .map(|(&channel, _)| channel)
        .filter(|_| trims.len() == 1);
    match lone_unity_member {
        Some(channel) => ListenSelection::solo(channel),
        None => ListenSelection::Multi(trims),
    }
}

/// Applies a listen-toggle click to the current selection
/// (spec/05-desktop-ui.md §5.2): plain (`multi_modifier = false`) = exclusive
/// solo (click the soloed channel again to release it); multi
/// (`multi_modifier = true`) = toggle that channel's membership in a
/// multi-listen mix. Originally the per-card 🎧 button's click handler
/// (M1.8); that button is gone as of M3.16's moded-solo rework, but this
/// stays the shared toggle primitive for `ToggleSoloFocused`/
/// `ToggleMultiFocused`'s keyboard path and — via its `multi_modifier = true`
/// arm — [`apply_solo_mode_click`]'s "subsequent clicks are additive
/// toggles" behavior while grid Solo mode is armed.
///
/// Both arms return the narrowest selection describing the audio they
/// produce ([`normalize_multi`]), so a multi-toggle that leaves one channel
/// at unity is a `Solo` — the two arms can't disagree about what a card
/// showing one channel in the operator's ears looks like.
pub fn apply_card_click(
    current: &ListenSelection,
    channel: u32,
    multi_modifier: bool,
) -> ListenSelection {
    if multi_modifier {
        let mut trims: HashMap<u32, f32> = match current {
            ListenSelection::Multi(t) => t.clone(),
            ListenSelection::Solo(c) => HashMap::from([(*c, 1.0)]),
            ListenSelection::None => HashMap::new(),
        };
        if trims.remove(&channel).is_none() {
            trims.insert(channel, 1.0);
        }
        normalize_multi(trims)
    } else {
        match current {
            ListenSelection::Solo(c) if *c == channel => ListenSelection::None,
            _ => ListenSelection::solo(channel),
        }
    }
}

/// Applies one grid-card click while Solo mode is armed (spec/05 §5.2 rev.
/// 2026-07-17, M3.16): the *first* click after arming replaces the whole
/// listen selection with just that channel — exclusive, discarding whatever
/// the selection held before arming (e.g. left over from a previous solo
/// session, since the selection persists across mode changes) — rather than
/// folding into it. Every click after that first one is an additive toggle:
/// [`apply_card_click`]'s `multi_modifier = true` path, which adds a
/// not-yet-listened channel to a multi-listen mix or drops an already-
/// listened one back out. Callers track `is_first_click_since_armed`
/// themselves (set on the armed transition, cleared after the first card
/// click), since that's UI-session state this pure function has no business
/// owning.
pub fn apply_solo_mode_click(
    current: &ListenSelection,
    channel: u32,
    is_first_click_since_armed: bool,
) -> ListenSelection {
    if is_first_click_since_armed {
        ListenSelection::solo(channel)
    } else {
        apply_card_click(current, channel, true)
    }
}

/// Undoes an armed [`apply_solo_mode_click`] toggle when the click that ran
/// it turns out to be the first half of a double-click (spec/05 §5.2's
/// double-click "escape hatch", M3.16 review fix): egui has no click delay,
/// so the plain-click toggle above already ran and mutated the selection one
/// frame before `double_clicked()` fires and opens the Timeline Window —
/// without this, that mutation (up to and including an exclusive replace of
/// a whole leftover multi-listen selection) would survive the double-click
/// irrecoverably.
///
/// `pending` is `(channel, prior_selection, prior_awaiting_first_click,
/// clicked_at)` — what the plain-click toggle overwrote, plus the
/// (`ui.input(|i| i.time)`) timestamp it was captured at, right before the
/// toggle ran (`app.rs`'s `PendingSoloClick`) — and `double_clicked_channel`
/// is the card `double_clicked()` just fired on. Returns `Some((selection,
/// awaiting_first_click))` to restore when `pending` belongs to that same
/// card *and* is still fresh enough to plausibly be this double-click's first
/// half, `None` otherwise (no pending click, pending click on a different
/// card, or a pending click too old to be it).
///
/// A channel match alone is **not** sufficient (round-1 review finding,
/// M3.16 review round 2): `pending_solo_click` is cleared on every mode
/// disarm and on every disarmed-branch click (see `app.rs`), but it can still
/// survive across an intervening disarmed click on a *different* card or
/// simply go stale if the operator never double-clicks at all — and egui's
/// `double_clicked()` is a pointer-global time+distance check (300 ms /
/// ~6 pt by default; see `egui::input_state::InputOptions`), not a
/// per-widget one, so it can fire for a card whose own most recent click
/// wasn't the one that wrote `pending`. `now - clicked_at <=
/// max_double_click_delay` bounds the record to (approximately) the same
/// window egui itself uses to decide a double-click occurred at all, closing
/// both the "stale armed click, much later disarm, much later still
/// double-click" case and the "stale pending on X, later click near X,
/// fresh click on X" pointer-global case in one check.
pub fn resolve_double_click_revert(
    pending: Option<(u32, ListenSelection, bool, f64)>,
    double_clicked_channel: u32,
    now: f64,
    max_double_click_delay: f64,
) -> Option<(ListenSelection, bool)> {
    let (pending_channel, prior_selection, prior_awaiting_first_click, clicked_at) = pending?;
    let fresh = (now - clicked_at) <= max_double_click_delay;
    (fresh && pending_channel == double_clicked_channel)
        .then_some((prior_selection, prior_awaiting_first_click))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_engine::transport::{Transport, TransportCommand};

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

    fn no_tints() -> HashMap<u32, AlertTint> {
        HashMap::new()
    }

    /// An empty cast — what every test that isn't specifically about actor
    /// resolution wants for `build_channel_cards`'s library argument.
    fn no_actors() -> mictrace_core::actor::ActorLibrary {
        mictrace_core::actor::ActorLibrary::default()
    }

    /// A card carrying whatever actor identity a title test needs. Channel
    /// 0 (so the index fallback reads "1") named "ULXD 1".
    fn titled_card(name: Option<&str>, role: Option<&str>) -> ChannelCardVm {
        ChannelCardVm {
            channel: 0,
            name: "ULXD 1".into(),
            rms_db: FLOOR_DB,
            peak_db: FLOOR_DB,
            clip: false,
            listen: ListenState::None,
            alert_tint: None,
            stale: false,
            patch_state: PatchState::Patched,
            rf_a_dbm: None,
            rf_b_dbm: None,
            quality: None,
            antennas: None,
            telemetry_profile: TelemetryProfile::default(),
            group_color: None,
            battery: None,
            carrier: None,
            mic_check: CardMicCheck::Unchecked,
            actor_name: name.map(str::to_string),
            actor_role: role.map(str::to_string),
            photo_relative: None,
            photo_id: None,
            spare: false,
        }
    }

    /// spec/05 §5.2's actor-first header: an assigned actor's name leads,
    /// ahead of the channel's own name.
    /// A receiver reporting `XX` — "no transmitter on this channel" — is
    /// telling us something, and must draw the strip (two hollow circles)
    /// rather than the unbound baseline. spec/05 §5.2: "the battery is flat"
    /// and "nothing is telling me about this channel" can never look alike.
    #[test]
    fn a_reported_but_idle_antenna_pair_counts_as_telemetry() {
        let mut card = titled_card(None, None);
        card.telemetry_profile = TelemetryProfile::UlxdQlxd;
        card.antennas = Some(mictrace_proto::Antennas { a: false, b: false });
        assert!(card.has_telemetry(), "`XX` is a reading, not its absence");

        card.antennas = None;
        assert!(
            !card.has_telemetry(),
            "nothing reported at all is the baseline case"
        );
    }

    /// Quality is no longer drawn (X.47), so it must not decide whether the
    /// strip has content — a ULX-D channel whose only telemetry is a derived
    /// quality value would reserve the strip and then paint nothing into it.
    #[test]
    fn derived_quality_alone_does_not_fill_the_strip() {
        let mut card = titled_card(None, None);
        card.telemetry_profile = TelemetryProfile::UlxdQlxd;
        card.quality = Some(4);
        assert!(
            !card.has_telemetry(),
            "ULX-D quality is derived from RF; it feeds alerts but draws nothing"
        );

        // The same value on a family that actually measures it does fill it.
        card.telemetry_profile = TelemetryProfile::Axient;
        assert!(
            card.has_telemetry(),
            "Axient reports quality itself, so its card draws it"
        );
    }

    /// Each family draws what it actually reports. The pair that matters:
    /// ULX-D spends the slot on the antenna it reports and never on the
    /// quality it doesn't, and Axient — which reports both — keeps quality.
    #[test]
    fn each_family_profile_draws_only_what_that_family_reports() {
        use mictrace_core::telemetry_cfg::{ShureSlpFamily, TelemetrySourceKind};
        let shure = |family| TelemetrySourceKind::ShureSlp {
            host: "10.249.2.39".into(),
            port: 2202,
            family,
            channels: 4,
        };

        let ulxd = TelemetryProfile::from_core_kind(&shure(ShureSlpFamily::UlxQlx));
        assert_eq!(ulxd, TelemetryProfile::UlxdQlxd);
        assert!(ulxd.shows_antennas());
        assert!(!ulxd.shows_quality(), "ULX-D's quality is derived from RF");

        let axient = TelemetryProfile::from_core_kind(&shure(ShureSlpFamily::Ad));
        assert_eq!(axient, TelemetryProfile::Axient);
        assert!(axient.shows_quality(), "AD reports a real 0-5 quality");
        assert!(axient.shows_antennas());

        // SLX-D reports neither, so it must claim neither.
        let slx = TelemetryProfile::from_core_kind(&shure(ShureSlpFamily::Slx));
        assert_eq!(slx, TelemetryProfile::RfAndBattery);
        assert!(!slx.shows_quality());
        assert!(!slx.shows_antennas());
    }

    /// Client mode has to reach the same layout from the wire twin of the
    /// same config, or spec/05 §5.2's card parity breaks.
    #[test]
    fn the_wire_and_core_family_mappings_agree() {
        use mictrace_core::telemetry_cfg::{
            ShureSlpFamily as CoreFamily, TelemetrySourceKind as CoreKind,
        };
        use mictrace_proto::{ShureSlpFamily as WireFamily, TelemetrySourceKind as WireKind};

        for (core, wire) in [
            (CoreFamily::UlxQlx, WireFamily::UlxQlx),
            (CoreFamily::Ad, WireFamily::Ad),
            (CoreFamily::Slx, WireFamily::Slx),
        ] {
            let from_core = TelemetryProfile::from_core_kind(&CoreKind::ShureSlp {
                host: "h".into(),
                port: 2202,
                family: core,
                channels: 4,
            });
            let from_wire = TelemetryProfile::from_wire_kind(&WireKind::ShureSlp {
                host: "h".into(),
                port: 2202,
                family: wire,
                channels: 4,
            });
            assert_eq!(from_core, from_wire, "{core:?} must map the same way");
        }

        assert_eq!(
            TelemetryProfile::from_core_kind(&CoreKind::MockDemo { channels: 2 }),
            TelemetryProfile::from_wire_kind(&WireKind::MockDemo { channels: 2 })
        );
    }

    /// A source that is polled but no longer in the config list (mid-removal)
    /// must fall back to the layout that draws only what every receiver
    /// reports, never to one that would invent a field.
    #[test]
    fn an_unknown_source_falls_back_to_the_safe_layout() {
        assert_eq!(TelemetryProfile::default(), TelemetryProfile::RfAndBattery);
        assert!(!TelemetryProfile::default().shows_quality());
        assert!(!TelemetryProfile::default().shows_antennas());
    }

    /// The antenna pair rides the same join every other telemetry field
    /// does, keyed on the resolved binding.
    #[test]
    fn joining_telemetry_carries_the_antenna_pair() {
        let update = mictrace_proto::TelemetryUpdate::new(
            "shure-slp:DDA1C0DD".into(),
            1,
            Some(0),
            Some(86),
            Some(-47),
            None,
            Some(4),
            true,
        )
        .with_antennas(Some(mictrace_proto::Antennas { a: true, b: false }));

        let profiles = profiles_from_configs(&[]);
        let joined = join_channel_telemetry(0, std::slice::from_ref(&update), &profiles);
        assert_eq!(
            joined.antennas,
            Some(mictrace_proto::Antennas { a: true, b: false })
        );
        // An unbound channel resolves to the empty default, antennas included.
        assert_eq!(
            join_channel_telemetry(9, &[update], &profiles).antennas,
            None
        );
    }

    #[test]
    fn card_title_leads_with_the_actor_name() {
        let card = titled_card(Some("Cole Drolet"), Some("Stage Manager"));
        assert_eq!(
            card_title(&card, crate::card_photo::CardLabel::ActorName),
            "Cole Drolet — ULXD 1"
        );
    }

    #[test]
    fn card_title_leads_with_the_role_when_the_grid_is_set_to_roles() {
        let card = titled_card(Some("Cole Drolet"), Some("Stage Manager"));
        assert_eq!(
            card_title(&card, crate::card_photo::CardLabel::ActorRole),
            "Stage Manager — ULXD 1"
        );
    }

    /// An uncast channel keeps exactly the header it had before actors
    /// existed — the channel index.
    #[test]
    fn card_title_falls_back_to_the_channel_index_with_no_actor() {
        let card = titled_card(None, None);
        for label in [
            crate::card_photo::CardLabel::ActorName,
            crate::card_photo::CardLabel::ActorRole,
        ] {
            assert_eq!(card_title(&card, label), "1 — ULXD 1");
        }
    }

    /// Role mode must not blank the header for an actor entered with a name
    /// and no role — it falls through to the other field rather than
    /// rendering a card nobody can identify.
    #[test]
    fn card_title_falls_back_to_the_other_field_when_the_chosen_one_is_blank() {
        let name_only = titled_card(Some("Cole Drolet"), Some(""));
        assert_eq!(
            card_title(&name_only, crate::card_photo::CardLabel::ActorRole),
            "Cole Drolet — ULXD 1"
        );

        let role_only = titled_card(Some("   "), Some("Stage Manager"));
        assert_eq!(
            card_title(&role_only, crate::card_photo::CardLabel::ActorName),
            "Stage Manager — ULXD 1"
        );
    }

    /// An actor bound but left entirely blank is indistinguishable from no
    /// actor for header purposes — the index is all that's left to show.
    #[test]
    fn card_title_falls_back_to_the_index_for_an_all_blank_actor() {
        let card = titled_card(Some(""), Some(""));
        assert_eq!(
            card_title(&card, crate::card_photo::CardLabel::ActorName),
            "1 — ULXD 1"
        );
    }

    /// Whitespace an operator leaves in a field must not produce a header
    /// that looks mis-indented against its neighbours in the grid.
    #[test]
    fn card_title_trims_the_lead_label() {
        let card = titled_card(Some("  Cole Drolet  "), None);
        assert_eq!(
            card_title(&card, crate::card_photo::CardLabel::ActorName),
            "Cole Drolet — ULXD 1"
        );
    }

    /// The toggle works in client mode too — a role is plain text on
    /// `ChannelSnapshot::actor`, unlike the headshot.
    #[test]
    fn client_mode_cards_carry_the_actor_role_for_the_toggle() {
        let snapshot = mictrace_proto::ChannelSnapshot::new(
            0,
            "ULXD 1".into(),
            mictrace_proto::CheckState::Unchecked,
        )
        .with_actor(Some(mictrace_proto::ActorProfileEntry::new(
            "Cole Drolet".into(),
            "Stage Manager".into(),
            None,
            None,
        )));
        let cards = build_network_channel_cards(
            &[snapshot],
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards[0].actor_role.as_deref(), Some("Stage Manager"));
        assert_eq!(
            card_title(&cards[0], crate::card_photo::CardLabel::ActorRole),
            "Stage Manager — ULXD 1"
        );
    }

    /// spec/04 §4.2's tri-state on the card badge (TODO M5.10), both
    /// builders: server mode from the core state, client mode from the
    /// wire snapshot — the badge must read identically on every screen in
    /// the booth (spec/05 §5.2's client-mode card parity rule).
    #[test]
    fn card_mic_check_badge_reflects_the_tri_state_in_both_modes() {
        let mut chans = channels();
        chans[0].mic_check = mictrace_core::mic_check::CheckState::Checked {
            by: "Cole".into(),
            at: 1,
        };
        chans[1].mic_check = mictrace_core::mic_check::CheckState::Attention;
        let cards = build_channel_cards(
            &chans,
            &[],
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards[0].mic_check, CardMicCheck::Checked);
        assert_eq!(cards[1].mic_check, CardMicCheck::Attention);

        let snapshots = vec![
            mictrace_proto::ChannelSnapshot::new(
                1,
                "Anna".into(),
                mictrace_proto::CheckState::Checked {
                    by: "Cole".into(),
                    at: 1,
                },
            ),
            mictrace_proto::ChannelSnapshot::new(
                2,
                "Ben".into(),
                mictrace_proto::CheckState::Attention,
            ),
        ];
        let network_cards = build_network_channel_cards(
            &snapshots,
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(network_cards[0].mic_check, CardMicCheck::Checked);
        assert_eq!(network_cards[1].mic_check, CardMicCheck::Attention);
    }

    #[test]
    fn card_reads_silence_when_no_meter_frame_present() {
        let cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].rms_db, FLOOR_DB);
        assert_eq!(cards[0].listen, ListenState::None);
        assert_eq!(cards[0].alert_tint, None);
    }

    #[test]
    fn card_joins_matching_meter_frame() {
        let meters = vec![MeterFrame {
            channel: 2,
            rms_db: -18.2,
            peak_db: -6.1,
            clip: true,
        }];
        let cards = build_channel_cards(
            &channels(),
            &meters,
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards[1].rms_db, -18.2);
        assert_eq!(cards[1].peak_db, -6.1);
        assert!(cards[1].clip);
        // Unmatched channel 1 stays silent, not cross-contaminated.
        assert_eq!(cards[0].rms_db, FLOOR_DB);
    }

    #[test]
    fn card_listen_state_reflects_selection() {
        let cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::solo(2),
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards[0].listen, ListenState::None);
        assert_eq!(cards[1].listen, ListenState::Soloed);

        let multi = ListenSelection::multi([(1, 1.0)]);
        let cards = build_channel_cards(
            &channels(),
            &[],
            &multi,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards[0].listen, ListenState::Multi);
        assert_eq!(cards[1].listen, ListenState::None);
    }

    #[test]
    fn card_carries_its_channels_alert_tint() {
        let mut tints = HashMap::new();
        tints.insert(2, AlertTint::Fd);
        let cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::None,
            &tints,
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards[0].alert_tint, None);
        assert_eq!(cards[1].alert_tint, Some(AlertTint::Fd));
    }

    /// spec/05 §5.2's headshot overlay (TODO M5.12): server mode carries
    /// both the actor's name (for the initials placeholder fallback) and
    /// its project-relative photo path through to the card unchanged, and
    /// a channel with no actor bound at all reads as `None`/`None` rather
    /// than panicking or defaulting to some fake value.
    #[test]
    fn card_carries_its_linked_actors_name_and_relative_photo_path() {
        let mut library = mictrace_core::actor::ActorLibrary::default();
        let anna = library.add(mictrace_core::actor::ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: None,
            notes: Vec::new(),
        });
        let mut chans = channels();
        chans[1].actor_link = Some(anna);

        let cards = build_channel_cards(
            &chans,
            &[],
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &library,
        );
        assert_eq!(cards[0].actor_name, None);
        assert_eq!(cards[0].photo_relative, None);
        assert_eq!(cards[1].actor_name, Some("Anna".to_string()));
        assert_eq!(cards[1].photo_relative, Some("actors/anna.jpg".to_string()));
    }

    /// One actor's details reach *every* card linked to them — the point of
    /// holding each person once (TODO X.31). Two channels linked to the same
    /// library entry must both render that entry, with no second copy of the
    /// data anywhere to fall out of sync.
    #[test]
    fn one_library_entry_feeds_every_channel_linked_to_it() {
        let mut library = mictrace_core::actor::ActorLibrary::default();
        let anna = library.add(mictrace_core::actor::ActorProfile::new("Anna", "Lead"));
        let mut chans = channels();
        chans[0].actor_link = Some(anna);
        chans[1].actor_link = Some(anna);

        let cards = build_channel_cards(
            &chans,
            &[],
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &library,
        );
        assert_eq!(cards[0].actor_name, Some("Anna".to_string()));
        assert_eq!(cards[1].actor_name, Some("Anna".to_string()));
    }

    /// A link pointing at a since-removed actor renders as an unbound
    /// channel (initials placeholder) rather than panicking —
    /// `ActorLibrary::profile_for`'s forgiving resolution, exercised at the
    /// surface an operator would actually see it on.
    #[test]
    fn a_card_with_a_dangling_actor_link_falls_back_to_no_actor() {
        let mut chans = channels();
        chans[0].actor_link = Some(99);

        let cards = build_channel_cards(
            &chans,
            &[],
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        assert_eq!(cards[0].actor_name, None);
        assert_eq!(cards[0].photo_relative, None);
    }

    /// Client mode carries the actor *name* the same way (it's part of
    /// `mictrace_proto::ChannelSnapshot`, wire-synced), but never a
    /// resolvable photo path -- `mictrace_proto::types::ChannelSnapshot::
    /// actor`'s own doc comment: a client has no project directory, so its
    /// card never carries a resolvable photo path — it carries the server's
    /// `photo_id` instead and fetches the image by that (spec/05 §5.2's
    /// client-mode card parity, extended to the photo overlay).
    #[test]
    fn network_card_carries_actor_name_and_photo_id_but_never_a_photo_path() {
        let snapshots = vec![
            mictrace_proto::ChannelSnapshot::new(
                1,
                "Anna".into(),
                mictrace_proto::CheckState::Unchecked,
            )
            .with_actor(Some(
                mictrace_proto::ActorProfileEntry::new(
                    "Anna".into(),
                    "Lead".into(),
                    None,
                    Some("actors/anna.jpg".into()),
                )
                .with_photo_id(Some(0xABCD)),
            )),
            mictrace_proto::ChannelSnapshot::new(
                2,
                "Ben".into(),
                mictrace_proto::CheckState::Unchecked,
            ),
        ];
        let cards = build_network_channel_cards(
            &snapshots,
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards[0].actor_name, Some("Anna".to_string()));
        assert_eq!(
            cards[0].photo_relative, None,
            "a client card must never carry a resolvable photo path"
        );
        assert_eq!(cards[0].photo_id, Some(0xABCD));
        assert_eq!(cards[1].actor_name, None);
        assert_eq!(cards[1].photo_relative, None);
        assert_eq!(cards[1].photo_id, None);
    }

    #[test]
    fn card_joins_matching_telemetry_by_channel() {
        let telemetry = vec![mictrace_proto::TelemetryUpdate::new(
            "mock:demo".into(),
            0,
            Some(2),
            Some(74),
            Some(-45),
            Some(-48),
            Some(4),
            true,
        )];
        let cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::None,
            &no_tints(),
            &telemetry,
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        // Unbound channel 1 reads every telemetry field as absent, never a
        // fake zero (spec/05 §5.2 "unbound... reads as silence").
        assert_eq!(cards[0].rf_a_dbm, None);
        assert_eq!(cards[0].rf_b_dbm, None);
        assert_eq!(cards[0].quality, None);
        assert_eq!(cards[0].battery, None);
        assert_eq!(cards[0].carrier, None);
        // The bound channel 2 picks up the matching update's fields.
        assert_eq!(cards[1].rf_a_dbm, Some(-45));
        assert_eq!(cards[1].rf_b_dbm, Some(-48));
        assert_eq!(cards[1].quality, Some(4));
        assert_eq!(cards[1].battery, Some(74));
        assert_eq!(cards[1].carrier, Some(true));
    }

    #[test]
    fn card_telemetry_is_absent_with_an_empty_telemetry_snapshot() {
        let cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
            &no_actors(),
        );
        for card in &cards {
            assert_eq!(card.rf_a_dbm, None);
            assert_eq!(card.rf_b_dbm, None);
            assert_eq!(card.quality, None);
            assert_eq!(card.battery, None);
            assert_eq!(card.carrier, None);
        }
    }

    #[test]
    fn join_channel_telemetry_matches_only_the_bound_channel() {
        let telemetry = vec![
            mictrace_proto::TelemetryUpdate::new(
                "mock:demo".into(),
                0,
                Some(4),
                Some(90),
                Some(-40),
                Some(-42),
                Some(5),
                true,
            ),
            // A second, still-unbound receiver channel from the same source
            // must never be confused with the bound one above.
            mictrace_proto::TelemetryUpdate::new(
                "mock:demo".into(),
                1,
                None,
                Some(10),
                Some(-90),
                None,
                Some(1),
                false,
            ),
        ];
        let bound = join_channel_telemetry(4, &telemetry, &HashMap::new());
        assert_eq!(bound.rf_a_dbm, Some(-40));
        assert_eq!(bound.rf_b_dbm, Some(-42));
        assert_eq!(bound.quality, Some(5));
        assert_eq!(bound.battery, Some(90));
        assert_eq!(bound.carrier, Some(true));

        let unbound = join_channel_telemetry(7, &telemetry, &HashMap::new());
        assert_eq!(unbound, ChannelTelemetryVm::default());

        let empty = join_channel_telemetry(4, &[], &HashMap::new());
        assert_eq!(empty, ChannelTelemetryVm::default());
    }

    #[test]
    fn plain_click_is_exclusive_solo_and_toggles_off() {
        let selection = apply_card_click(&ListenSelection::None, 5, false);
        assert_eq!(selection, ListenSelection::Solo(5));
        // Soloing a different channel replaces, not adds.
        let selection = apply_card_click(&selection, 7, false);
        assert_eq!(selection, ListenSelection::Solo(7));
        // Clicking the already-soloed channel again releases it.
        let selection = apply_card_click(&selection, 7, false);
        assert_eq!(selection, ListenSelection::None);
    }

    #[test]
    fn cmd_click_builds_and_toggles_multi_listen() {
        // A multi-toggle onto an empty selection is one channel at unity —
        // audibly a solo, so `normalize_multi` says so rather than leaving a
        // one-member `Multi` that would paint the green sum ring.
        let selection = apply_card_click(&ListenSelection::None, 5, true);
        assert_eq!(selection, ListenSelection::Solo(5));

        let selection = apply_card_click(&selection, 7, true);
        let ListenSelection::Multi(trims) = &selection else {
            panic!("expected Multi, got {selection:?}");
        };
        assert_eq!(trims.len(), 2);

        // Toggling the last two members off returns to None — via `Solo(7)`
        // on the way down, since dropping 5 leaves one channel at unity.
        let selection = apply_card_click(&selection, 5, true);
        assert_eq!(selection, ListenSelection::Solo(7));
        let selection = apply_card_click(&selection, 7, true);
        assert_eq!(selection, ListenSelection::None);
    }

    fn column(min: f32, max: f32) -> WaveformColumn {
        WaveformColumn { min, max }
    }

    #[test]
    fn card_window_takes_exactly_the_newest_card_columns_of_a_full_ring() {
        // A full-replay-window snapshot (300 s @ 60 col/s, the shape both
        // modes' rings hold — server since M2.2, client since M4.14's
        // ReplayConfig resize) must shrink to the card's ~60 s view, keeping
        // the NEWEST columns: this is the twice-shipped time-zoom parity bug
        // (spec/05 §5.2) the helper exists to pin.
        let full: Vec<WaveformColumn> = (0..CARD_WAVEFORM_COLUMNS + 10)
            .map(|i| column(0.0, i as f32))
            .collect();
        let window = card_window(&full);
        assert_eq!(window.len(), CARD_WAVEFORM_COLUMNS);
        assert_eq!(window[0].max, 10.0);
        assert_eq!(
            window.last().unwrap().max,
            (CARD_WAVEFORM_COLUMNS + 9) as f32
        );
    }

    #[test]
    fn card_window_passes_a_younger_than_sixty_seconds_snapshot_through() {
        // A young session/connection with fewer columns than the card view
        // renders everything it has — no panic, no padding here (the flat
        // left pad is card_waveform_amplitudes' empty-input job).
        let young: Vec<WaveformColumn> = (0..5).map(|i| column(0.0, i as f32)).collect();
        assert_eq!(card_window(&young).len(), 5);
        assert!(card_window(&[]).is_empty());
    }

    #[test]
    fn waveform_amplitude_is_unipolar_max_of_abs_min_and_abs_max() {
        // A negative-dominated column must read at |min| (spec/05 §5.2:
        // unipolar max(|min|, |max|)), not at its smaller positive peak.
        let mut out = Vec::new();
        card_waveform_amplitudes(&[column(-0.8, 0.3)], 1, &mut out);
        assert_eq!(out, vec![0.8]);
        card_waveform_amplitudes(&[column(-0.2, 0.6)], 1, &mut out);
        assert_eq!(out, vec![0.6]);
    }

    #[test]
    fn waveform_redecimation_keeps_the_bucket_max_so_transients_survive() {
        // 6 columns → 3 px: each pixel takes the loudest of its two columns.
        let columns = [
            column(-0.1, 0.1),
            column(-0.9, 0.2), // spike lands in px 0
            column(0.0, 0.0),
            column(-0.05, 0.4),
            column(-0.3, 0.3),
            column(0.0, 0.05),
        ];
        let mut out = Vec::new();
        card_waveform_amplitudes(&columns, 3, &mut out);
        assert_eq!(out, vec![0.9, 0.4, 0.3]);
    }

    #[test]
    fn waveform_wider_than_columns_spans_each_column_over_pixels() {
        let columns = [column(-0.5, 0.1), column(0.0, 0.25)];
        let mut out = Vec::new();
        card_waveform_amplitudes(&columns, 4, &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.25, 0.25]);
    }

    #[test]
    fn waveform_silence_and_empty_input_read_flat() {
        let mut out = vec![9.9]; // stale contents must be cleared
        card_waveform_amplitudes(&[], 5, &mut out);
        assert_eq!(out, vec![0.0; 5]);

        let silent = [column(0.0, 0.0); 4];
        card_waveform_amplitudes(&silent, 2, &mut out);
        assert_eq!(out, vec![0.0; 2]);

        card_waveform_amplitudes(&silent, 0, &mut out);
        assert!(out.is_empty());
    }

    /// TODO M4.12, spec/05 §5.2's "client-mode card parity": unlike
    /// `NetworkTimeline` (a compacting `VecDeque`, TODO M4.11's own
    /// root-cause bug), `NetworkWaveforms` is a fixed, index-addressed ring
    /// — the exact shape `engine_thread::LatestWaveforms::snapshot_channel`
    /// itself is (oldest column first, right edge = now, unwritten/evicted
    /// positions read `{0.0, 0.0}`) — so there's no reshaping function to
    /// test here the way `timeline_points_from_network` needed one; the
    /// parity claim is that a real, populated `NetworkWaveforms` snapshot
    /// feeds `card_waveform_amplitudes` identically to a hand-built
    /// window shaped exactly the way the server-side ring's own tests
    /// (`engine_thread::tests::latest_waveforms_snapshot_is_oldest_first_
    /// with_silent_left_padding`) already establish it behaves.
    #[test]
    fn network_waveforms_snapshot_feeds_card_waveform_amplitudes_with_the_same_shape_a_server_side_snapshot_does(
    ) {
        use mictrace_server::net::client_audio::{NetworkWaveforms, WAVEFORM_RING_LEN};

        // A young connection: only a handful of columns received so far,
        // starting partway into the ring (absolute index 10, not 0) --
        // exercises the same "silent left padding" shape a young
        // server-side session's `LatestWaveforms::snapshot_channel` window
        // has.
        let received: Vec<WaveformColumn> = (0..5)
            .map(|i| column(-0.1 * (i as f32 + 1.0), 0.1 * (i as f32 + 1.0)))
            .collect();
        let mut data = Vec::new();
        for c in &received {
            data.push(mictrace_proto::quantize_waveform_sample(c.min));
            data.push(mictrace_proto::quantize_waveform_sample(c.max));
        }
        let batch = mictrace_proto::WaveformBatch::new(10, 1, received.len() as u8, data);

        let network = NetworkWaveforms::default();
        network.push(&batch);
        let mut client_columns = Vec::new();
        let end = network.snapshot_channel(0, &mut client_columns);
        assert_eq!(end, 15);
        assert_eq!(client_columns.len(), WAVEFORM_RING_LEN);

        // The equivalent server-shaped window: same fixed length, silent
        // left padding, the same 5 received columns (dequantized through
        // the identical lossy round trip) pinned to the right edge --
        // exactly `LatestWaveforms::snapshot_channel`'s own documented
        // contract.
        let mut server_columns = vec![column(0.0, 0.0); WAVEFORM_RING_LEN];
        for (i, c) in received.iter().enumerate() {
            let dequantized = column(
                mictrace_proto::dequantize_waveform_sample(
                    mictrace_proto::quantize_waveform_sample(c.min),
                ),
                mictrace_proto::dequantize_waveform_sample(
                    mictrace_proto::quantize_waveform_sample(c.max),
                ),
            );
            server_columns[WAVEFORM_RING_LEN - received.len() + i] = dequantized;
        }
        assert_eq!(
            client_columns, server_columns,
            "a NetworkWaveforms snapshot must be shaped exactly like a server-side LatestWaveforms one"
        );

        let width_px = 64;
        let mut client_amps = Vec::new();
        let mut server_amps = Vec::new();
        card_waveform_amplitudes(&client_columns, width_px, &mut client_amps);
        card_waveform_amplitudes(&server_columns, width_px, &mut server_amps);
        assert_eq!(client_amps, server_amps);
    }

    #[test]
    fn scrub_window_amplitude_keeps_sign_unlike_the_cards_unipolar_view() {
        // Same negative-dominated column as the unipolar test above, but the
        // scrub window must report both real extremes, not just |min|.
        let mut out = Vec::new();
        scrub_window_amplitudes(&[column(-0.8, 0.3)], 1, &mut out);
        assert_eq!(out, vec![(-0.8, 0.3)]);
    }

    #[test]
    fn scrub_window_redecimation_keeps_the_bucket_extremes_so_transients_survive() {
        // 6 columns → 3 px: each pixel takes the loudest excursion on each
        // side of its two columns (mirrors the card's bucket-max test, but
        // signed).
        let columns = [
            column(-0.1, 0.1),
            column(-0.9, 0.2), // spike lands in px 0
            column(0.0, 0.0),
            column(-0.05, 0.4),
            column(-0.3, 0.3),
            column(0.0, 0.05),
        ];
        let mut out = Vec::new();
        scrub_window_amplitudes(&columns, 3, &mut out);
        assert_eq!(out, vec![(-0.9, 0.2), (-0.05, 0.4), (-0.3, 0.3)]);
    }

    #[test]
    fn scrub_window_wider_than_columns_spans_each_column_over_pixels() {
        let columns = [column(-0.5, 0.1), column(-0.1, 0.25)];
        let mut out = Vec::new();
        scrub_window_amplitudes(&columns, 4, &mut out);
        assert_eq!(
            out,
            vec![(-0.5, 0.1), (-0.5, 0.1), (-0.1, 0.25), (-0.1, 0.25)]
        );
    }

    #[test]
    fn scrub_window_silence_and_empty_input_read_flat() {
        let mut out = vec![(9.9, 9.9)]; // stale contents must be cleared
        scrub_window_amplitudes(&[], 5, &mut out);
        assert_eq!(out, vec![(0.0, 0.0); 5]);

        let silent = [column(0.0, 0.0); 4];
        scrub_window_amplitudes(&silent, 2, &mut out);
        assert_eq!(out, vec![(0.0, 0.0); 2]);

        scrub_window_amplitudes(&silent, 0, &mut out);
        assert!(out.is_empty());
    }

    const RATE: u32 = 48_000;
    /// The window length every test below assumes — spec/02's standard
    /// 300 s ring; production callers pass the session's actual configured
    /// `replay_window_secs` (M2.2) instead of this fixed value.
    const WINDOW_SECS: u64 = 300;
    /// Samples in the `WINDOW_SECS` window at 48 kHz.
    const WINDOW: u64 = WINDOW_SECS * RATE as u64;

    fn snap(state: TransportState, live_edge: u64) -> TransportSnapshot {
        TransportSnapshot { state, live_edge }
    }

    #[test]
    fn strip_live_pins_cursor_to_now_and_reads_live() {
        let vm = build_transport_strip(snap(TransportState::Live, 2 * WINDOW), RATE, WINDOW_SECS);
        assert!(!vm.in_replay);
        assert!(!vm.playing);
        assert_eq!(vm.cursor_label, "LIVE");
        assert_eq!(vm.cursor_fraction, 1.0);
        assert_eq!(vm.recorded_fraction, 1.0);
    }

    #[test]
    fn strip_young_session_shows_partial_recorded_extent() {
        // 150 s recorded of the 300 s window → the right half holds audio.
        let vm = build_transport_strip(snap(TransportState::Live, WINDOW / 2), RATE, WINDOW_SECS);
        assert!((vm.recorded_fraction - 0.5).abs() < 1e-6);
    }

    #[test]
    fn strip_replay_formats_the_spec_cursor_time() {
        // Spec/05 §5.4's example readout: 2 min 31.4 s behind now.
        let behind = (151.4 * f64::from(RATE)) as u64;
        let live_edge = 2 * WINDOW;
        let state = TransportState::Replay {
            cursor: live_edge - behind,
            playing: true,
        };
        let vm = build_transport_strip(snap(state, live_edge), RATE, WINDOW_SECS);
        assert!(vm.in_replay);
        assert!(vm.playing);
        assert_eq!(vm.cursor_label, "-02:31.4");
        // 151.4 s behind on a 300 s window.
        let expected = 1.0 - 151.4 / 300.0;
        assert!((f64::from(vm.cursor_fraction) - expected).abs() < 1e-4);
    }

    #[test]
    fn strip_cursor_older_than_the_window_clamps_to_the_left_edge() {
        let state = TransportState::Replay {
            cursor: 0,
            playing: false,
        };
        let vm = build_transport_strip(snap(state, 3 * WINDOW), RATE, WINDOW_SECS);
        assert_eq!(vm.cursor_fraction, 0.0);
        assert!(!vm.playing);
    }

    // --- Client-mode transport-mirror tests (spec/03 §3.2 "client-side
    // mirror, no server feedback in v1", TODO M4.14) ----------------------
    //
    // `MictraceApp::client_transport` is a plain `mictrace_engine::
    // transport::Transport` (the exact type these tests drive directly),
    // ticked once per frame by `MictraceApp::advance_client_transport` with
    // however many samples elapsed in real time since the last tick — these
    // tests prove that same mechanism (command -> tick -> build_transport_
    // strip) independent of any live `egui`/`ClientSession`, matching every
    // other viewmodel test in this module's "pure function, no UI" shape.

    #[test]
    fn transport_mirror_strip_renders_replay_after_a_seek_settles() {
        let mut mirror = Transport::new();
        let live_edge = 10 * WINDOW;
        mirror.command(
            TransportCommand::Seek(live_edge - RATE as u64 * 5),
            live_edge,
        );
        // Two ticks: the click-free fade protocol
        // (`mictrace_engine::transport`'s own module doc comment) stages a
        // seek across a ramp-down tick and a ramp-up tick before `state()`
        // reflects it — the same two-tick settle
        // `advance_client_transport`'s per-frame ticking naturally produces
        // across two UI frames.
        mirror.tick(0, live_edge);
        mirror.tick(0, live_edge);
        let vm = build_transport_strip(snap(mirror.state(), live_edge), RATE, WINDOW_SECS);
        assert!(vm.in_replay, "a settled seek must render as REPLAY");
        assert!(vm.playing, "a fresh seek from live starts playing");
        assert_eq!(vm.cursor_label, "-00:05.0");
    }

    #[test]
    fn transport_mirror_cursor_extrapolates_forward_while_playing_between_ticks() {
        let mut mirror = Transport::new();
        let live_edge = 10 * WINDOW;
        let start_cursor = live_edge - RATE as u64 * 10; // 10 s behind
        mirror.command(TransportCommand::Seek(start_cursor), live_edge);
        mirror.tick(0, live_edge);
        mirror.tick(0, live_edge); // settled into Replay { playing: true }

        // A later frame's tick, `elapsed_samples` standing in for
        // `advance_client_transport`'s real-time-derived block length —
        // one second's worth at this connection's sample rate.
        let elapsed_samples = u64::from(RATE);
        mirror.tick(elapsed_samples, live_edge);

        let TransportState::Replay { cursor, playing } = mirror.state() else {
            panic!("expected Replay, got {:?}", mirror.state());
        };
        assert!(playing);
        assert_eq!(
            cursor,
            start_cursor + elapsed_samples,
            "the cursor must extrapolate forward by exactly the elapsed samples while playing"
        );
        let vm = build_transport_strip(snap(mirror.state(), live_edge), RATE, WINDOW_SECS);
        assert!(vm.in_replay);
        // Now 9 s behind (10 s minus the 1 s that just elapsed).
        assert_eq!(vm.cursor_label, "-00:09.0");
    }

    #[test]
    fn transport_mirror_cursor_holds_still_while_paused_between_ticks() {
        let mut mirror = Transport::new();
        let live_edge = 10 * WINDOW;
        // `TogglePlay` from Live enters replay *paused* at the live edge
        // ("freeze now" — `TransportCommand::TogglePlay`'s own doc comment).
        mirror.command(TransportCommand::TogglePlay, live_edge);
        mirror.tick(0, live_edge);
        mirror.tick(0, live_edge);
        let paused_cursor = match mirror.state() {
            TransportState::Replay { cursor, playing } => {
                assert!(!playing);
                cursor
            }
            other => panic!("expected paused Replay, got {other:?}"),
        };

        // Elapsed real time must not move a paused cursor.
        mirror.tick(u64::from(RATE) * 3, live_edge);
        assert_eq!(
            mirror.state(),
            TransportState::Replay {
                cursor: paused_cursor,
                playing: false
            }
        );
    }

    #[test]
    fn scrub_seek_sample_inverts_the_bar_fractions() {
        let live_edge = 2 * WINDOW;
        assert_eq!(
            scrub_seek_sample(1.0, live_edge, RATE, WINDOW_SECS),
            live_edge
        );
        assert_eq!(
            scrub_seek_sample(0.0, live_edge, RATE, WINDOW_SECS),
            live_edge - WINDOW
        );
        assert_eq!(
            scrub_seek_sample(0.5, live_edge, RATE, WINDOW_SECS),
            live_edge - WINDOW / 2
        );
        // A session younger than the window saturates at sample 0 instead of
        // wrapping; out-of-range fractions clamp.
        assert_eq!(scrub_seek_sample(0.0, WINDOW / 4, RATE, WINDOW_SECS), 0);
        assert_eq!(
            scrub_seek_sample(7.0, live_edge, RATE, WINDOW_SECS),
            live_edge
        );
        assert_eq!(
            scrub_seek_sample(-3.0, live_edge, RATE, WINDOW_SECS),
            live_edge - WINDOW
        );
    }

    #[test]
    fn export_range_covers_cursor_to_now_in_replay_and_the_whole_window_live() {
        let live_edge = 2 * WINDOW;
        let state = TransportState::Replay {
            cursor: live_edge - 1_000,
            playing: true,
        };
        assert_eq!(
            export_range(snap(state, live_edge), RATE, WINDOW_SECS),
            live_edge - 1_000..live_edge
        );
        assert_eq!(
            export_range(snap(TransportState::Live, live_edge), RATE, WINDOW_SECS),
            live_edge - WINDOW..live_edge
        );
    }

    #[test]
    fn drag_select_range_sorts_regardless_of_drag_direction() {
        let live_edge = 2 * WINDOW;
        let forward = drag_select_range(0.25, 0.75, live_edge, RATE, WINDOW_SECS);
        let backward = drag_select_range(0.75, 0.25, live_edge, RATE, WINDOW_SECS);
        assert_eq!(forward, backward);
        assert!(forward.start < forward.end);
    }

    #[test]
    fn drag_select_range_collapses_to_empty_when_both_edges_match() {
        let live_edge = 2 * WINDOW;
        let range = drag_select_range(0.5, 0.5, live_edge, RATE, WINDOW_SECS);
        assert_eq!(range.start, range.end);
    }

    #[test]
    fn marker_fraction_matches_cursor_fraction_for_the_same_instant() {
        // marker_fraction generalizes cursor_fraction to an arbitrary `at` —
        // feeding it the replay cursor's own sample time must reproduce the
        // exact fraction `build_transport_strip` already computed for it.
        let live_edge = 2 * WINDOW;
        let behind = (151.4 * f64::from(RATE)) as u64;
        let cursor = live_edge - behind;
        let state = TransportState::Replay {
            cursor,
            playing: true,
        };
        let vm = build_transport_strip(snap(state, live_edge), RATE, WINDOW_SECS);
        let marker = marker_fraction(cursor, live_edge, RATE, WINDOW_SECS);
        assert!((marker - vm.cursor_fraction).abs() < 1e-4);
    }

    #[test]
    fn marker_fraction_clamps_older_than_window_events_to_the_left_edge() {
        assert_eq!(marker_fraction(0, 3 * WINDOW, RATE, WINDOW_SECS), 0.0);
    }

    #[test]
    fn marker_in_window_drops_events_older_than_the_window() {
        assert!(marker_in_window(WINDOW, 2 * WINDOW, RATE, WINDOW_SECS));
        assert!(!marker_in_window(0, 2 * WINDOW + 1, RATE, WINDOW_SECS));
        assert!(marker_in_window(0, 10 * WINDOW, 0, WINDOW_SECS));
    }

    #[test]
    fn marker_fraction_pins_a_just_now_event_to_the_right_edge() {
        let live_edge = 2 * WINDOW;
        assert_eq!(
            marker_fraction(live_edge, live_edge, RATE, WINDOW_SECS),
            1.0
        );
    }

    fn point(fd_score: f32) -> TimelinePoint {
        TimelinePoint {
            rms_db: -20.0,
            peak_db: -10.0,
            fd_score,
        }
    }

    #[test]
    fn fd_amplitudes_redecimation_keeps_the_bucket_max_so_a_spike_survives() {
        // 6 points → 3 px: each pixel takes the worst (highest) score of its
        // two points, mirroring `card_waveform_amplitudes`'s own bucket-max
        // test — a brief fault must survive shrinking to card width.
        let points = [
            point(5.0),
            point(87.0), // spike lands in px 0
            point(0.0),
            point(12.0),
            point(30.0),
            point(4.0),
        ];
        let mut out = Vec::new();
        fd_amplitudes(&points, 3, &mut out);
        assert_eq!(out, vec![87.0, 12.0, 30.0]);
    }

    #[test]
    fn fd_amplitudes_wider_than_points_spans_each_point_over_pixels() {
        let points = [point(10.0), point(70.0)];
        let mut out = Vec::new();
        fd_amplitudes(&points, 4, &mut out);
        assert_eq!(out, vec![10.0, 10.0, 70.0, 70.0]);
    }

    #[test]
    fn fd_amplitudes_empty_input_reads_flat_zero() {
        let mut out = vec![9.9]; // stale contents must be cleared
        fd_amplitudes(&[], 5, &mut out);
        assert_eq!(out, vec![0.0; 5]);

        fd_amplitudes(&[point(0.0)], 0, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn fd_score_fraction_spans_the_0_to_100_scale() {
        assert_eq!(fd_score_fraction(0), 0.0);
        assert_eq!(fd_score_fraction(100), 1.0);
        assert_eq!(fd_score_fraction(60), 0.6);
    }

    #[test]
    fn fd_score_fraction_clamps_past_100() {
        assert_eq!(fd_score_fraction(200), 1.0);
    }

    #[test]
    fn amplitude_to_db_floors_silence_and_matches_known_values() {
        assert_eq!(amplitude_to_db(0.0), FLOOR_DB);
        // 0 dBFS at full scale.
        assert!((amplitude_to_db(1.0) - 0.0).abs() < 1e-4);
        // -6 dBFS at half scale.
        assert!((amplitude_to_db(0.5) - (-6.0206)).abs() < 1e-2);
    }

    #[test]
    fn crosshair_at_reports_time_and_level_from_the_hovered_column() {
        let columns = [column(-0.9, 0.2), column(-0.1, 0.1), column(-0.1, 0.5)];
        let fd_points = [point(12.0), point(40.0), point(90.0)];
        let live_edge = 2 * WINDOW;
        let readout = crosshair_at(0.0, &columns, &fd_points, live_edge, RATE, WINDOW_SECS);
        assert_eq!(readout.time_label, "-05:00.0"); // left edge = WINDOW_SECS ago
        assert_eq!(readout.level_db, Some(amplitude_to_db(0.9)));
        assert_eq!(readout.fd_score, Some(12.0));

        // Right edge (fraction 1.0) must clamp into the last column/point,
        // not read one past the end.
        let readout = crosshair_at(1.0, &columns, &fd_points, live_edge, RATE, WINDOW_SECS);
        assert_eq!(readout.time_label, "-00:00.0");
        assert_eq!(readout.level_db, Some(amplitude_to_db(0.5)));
        assert_eq!(readout.fd_score, Some(90.0));
    }

    #[test]
    fn crosshair_at_reports_no_level_or_score_with_empty_series() {
        let readout = crosshair_at(0.5, &[], &[], 2 * WINDOW, RATE, WINDOW_SECS);
        assert_eq!(readout.level_db, None);
        assert_eq!(readout.fd_score, None);
    }

    #[test]
    fn solo_mode_first_click_exclusively_replaces_any_leftover_selection() {
        // Arming Solo mode with an existing multi-listen selection left over
        // from a previous session must not fold the new click into it — the
        // first click after arming is exclusive (spec/05 §5.2).
        let leftover = ListenSelection::multi([(1, 1.0), (2, 1.0)]);
        let selection = apply_solo_mode_click(&leftover, 5, true);
        assert_eq!(selection, ListenSelection::Solo(5));
    }

    #[test]
    fn solo_mode_subsequent_clicks_are_additive_toggles() {
        // First click (armed) is exclusive; every click after that builds a
        // multi-listen sum, and clicking an already-listened channel drops
        // it back out — same additive-toggle behavior a ⌘-click already had.
        let selection = apply_solo_mode_click(&ListenSelection::None, 3, true);
        assert_eq!(selection, ListenSelection::Solo(3));

        let selection = apply_solo_mode_click(&selection, 7, false);
        let ListenSelection::Multi(trims) = &selection else {
            panic!("expected Multi, got {selection:?}");
        };
        assert_eq!(trims.len(), 2);
        assert!(trims.contains_key(&3));
        assert!(trims.contains_key(&7));

        // Clicking a solo'd/listened card again (still not the first click)
        // drops it back out, per spec/05 §5.2's "clicking a solo'd card
        // drops it back out." What's left is one channel at unity, so it
        // collapses back to `Solo` (`normalize_multi`) — the operator hears
        // exactly what a first armed click on 7 would have given them, and
        // the ring says amber in both cases instead of depending on which
        // route got them there.
        let selection = apply_solo_mode_click(&selection, 3, false);
        assert_eq!(selection, ListenSelection::Solo(7));
    }

    /// The colour rule this normalization exists for (spec/05 §5.2): amber
    /// solo ring = one channel in your ears, `ACCENT_MULTI` green = a sum.
    /// Whittling a mix down to one member used to leave `ListenState::Multi`
    /// — a green ring over audio identical to a solo — so the ring reported
    /// how the operator got there rather than what they hear.
    #[test]
    fn whittling_a_multi_listen_down_to_one_channel_paints_the_amber_solo_ring() {
        let selection = apply_solo_mode_click(&ListenSelection::None, 1, true);
        let selection = apply_solo_mode_click(&selection, 2, false);
        assert_eq!(listen_state_for(&selection, 1), ListenState::Multi);
        assert_eq!(listen_state_for(&selection, 2), ListenState::Multi);

        let selection = apply_solo_mode_click(&selection, 2, false);
        assert_eq!(listen_state_for(&selection, 1), ListenState::Soloed);
        assert_eq!(listen_state_for(&selection, 2), ListenState::None);
    }

    /// A lone member at a non-unity trim is *not* audibly a solo — `Solo`
    /// has nowhere to put the trim, so promoting it would change the gain.
    /// It keeps the sum ring, which is honest: it isn't unity-gain listen.
    #[test]
    fn a_lone_non_unity_trim_stays_a_multi_rather_than_silently_going_to_unity() {
        let selection = apply_card_click(&ListenSelection::multi([(3, 0.5), (9, 1.0)]), 9, true);
        assert_eq!(selection, ListenSelection::multi([(3, 0.5)]));
    }

    #[test]
    fn double_click_revert_restores_the_matching_channels_pending_click() {
        // The exact live-show scenario from the M3.16 review finding: armed,
        // listening to {3, 7}, double-clicking card 9 to inspect it must not
        // leave card 9 exclusively soloed once the Timeline Window opens.
        let leftover = ListenSelection::multi([(3, 1.0), (7, 1.0)]);
        let restore =
            resolve_double_click_revert(Some((9, leftover.clone(), false, 10.0)), 9, 10.2, 0.3);
        assert_eq!(restore, Some((leftover, false)));
    }

    #[test]
    fn double_click_revert_is_a_noop_with_no_pending_click() {
        assert_eq!(resolve_double_click_revert(None, 9, 10.0, 0.3), None);
    }

    #[test]
    fn double_click_revert_ignores_a_pending_click_on_a_different_channel() {
        // Guards against a `double_clicked()` on card 9 incorrectly
        // reverting a plain click that actually landed on a different card.
        let selection = ListenSelection::solo(3);
        let restore = resolve_double_click_revert(Some((3, selection, false, 10.0)), 9, 10.1, 0.3);
        assert_eq!(restore, None);
    }

    #[test]
    fn double_click_revert_ignores_a_stale_pending_click_even_on_the_same_channel() {
        // Round-2 review finding: a `pending_solo_click` that survived from
        // minutes ago (e.g. armed click, then disarm, then an unrelated much
        // later double-click on the same card) must not be resurrected just
        // because the channel happens to match.
        let leftover = ListenSelection::multi([(3, 1.0), (7, 1.0)]);
        let restore = resolve_double_click_revert(Some((9, leftover, false, 10.0)), 9, 400.0, 0.3);
        assert_eq!(restore, None);
    }

    #[test]
    fn double_click_revert_accepts_a_pending_click_comfortably_within_the_delay() {
        // Well inside the window egui itself would recognize as a
        // double-click — not right at the boundary, since f64 subtraction
        // there is one ULP shy of exact and not what this test cares about.
        let leftover = ListenSelection::solo(9);
        let restore =
            resolve_double_click_revert(Some((9, leftover.clone(), false, 10.0)), 9, 10.2, 0.3);
        assert_eq!(restore, Some((leftover, false)));
    }

    #[test]
    fn cmd_click_on_existing_solo_starts_a_multi_with_both() {
        let solo = ListenSelection::solo(3);
        let selection = apply_card_click(&solo, 9, true);
        let ListenSelection::Multi(trims) = &selection else {
            panic!("expected Multi, got {selection:?}");
        };
        assert_eq!(trims.len(), 2);
        assert!(trims.contains_key(&3));
        assert!(trims.contains_key(&9));
    }

    // --- TODO M4.8: client-mode network-fed view-model tests ---------------

    #[test]
    fn network_meters_stale_is_true_before_any_clock_estimate() {
        assert!(network_meters_stale(1_000, None, 48_000));
    }

    #[test]
    fn network_meters_stale_boundary_is_exactly_the_threshold_in_samples() {
        let sample_rate = 48_000u32;
        let threshold_samples = (NETWORK_METERS_STALE_SECS * f64::from(sample_rate)) as u64;
        let now = 10_000_000u64;
        // Exactly at the threshold: not yet stale ("more than" the doc
        // comment's own wording).
        assert!(!network_meters_stale(
            now - threshold_samples,
            Some(now),
            sample_rate
        ));
        // One sample past it: stale.
        assert!(network_meters_stale(
            now - threshold_samples - 1,
            Some(now),
            sample_rate
        ));
    }

    #[test]
    fn network_meters_stale_is_false_for_a_fresh_batch() {
        assert!(!network_meters_stale(999_900, Some(1_000_000), 48_000));
    }

    fn wire_channels() -> Vec<mictrace_proto::ChannelSnapshot> {
        vec![
            mictrace_proto::ChannelSnapshot::new(
                1,
                "Anna".into(),
                mictrace_proto::CheckState::Unchecked,
            ),
            mictrace_proto::ChannelSnapshot::new(
                2,
                "Ben".into(),
                mictrace_proto::CheckState::Unchecked,
            ),
        ]
    }

    fn meters_snapshot(
        clock: u64,
        frames: Vec<mictrace_proto::MeterFrame>,
    ) -> mictrace_server::net::client_audio::MetersSnapshot {
        mictrace_server::net::client_audio::MetersSnapshot {
            clock,
            batch: mictrace_proto::MeterBatch::new(frames),
        }
    }

    #[test]
    fn network_card_reads_silent_and_stale_with_no_meters_batch_at_all() {
        let cards = build_network_channel_cards(
            &wire_channels(),
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].rms_db, FLOOR_DB);
        assert!(cards[0].stale);
    }

    #[test]
    fn network_card_joins_matching_meter_frame_by_wire_channel_id() {
        let frames = vec![mictrace_proto::MeterFrame {
            channel: 2,
            rms_db: -18.2,
            peak_db: -6.1,
            clip: true,
        }];
        let snapshot = meters_snapshot(1_000_000, frames);
        let cards = build_network_channel_cards(
            &wire_channels(),
            Some(&snapshot),
            Some(1_000_000),
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards[1].rms_db, -18.2);
        assert_eq!(cards[1].peak_db, -6.1);
        assert!(cards[1].clip);
        assert!(!cards[1].stale);
        // Unmatched channel 1 stays silent, not cross-contaminated.
        assert_eq!(cards[0].rms_db, FLOOR_DB);
    }

    #[test]
    fn network_card_dims_when_the_batch_is_older_than_the_stale_threshold() {
        let snapshot = meters_snapshot(0, vec![]);
        let cards = build_network_channel_cards(
            &wire_channels(),
            Some(&snapshot),
            Some(10_000_000), // ~208ms of samples at 48kHz behind clock=0... use a bigger gap
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        // clock=0, estimated now = 10_000_000 samples (~208s) later --
        // comfortably past the 1s threshold.
        assert!(cards[0].stale);
    }

    #[test]
    fn network_card_listen_state_reflects_the_local_selection() {
        let cards = build_network_channel_cards(
            &wire_channels(),
            None,
            None,
            Some(48_000),
            &ListenSelection::solo(2),
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards[0].listen, ListenState::None);
        assert_eq!(cards[1].listen, ListenState::Soloed);
    }

    #[test]
    fn network_card_carries_its_channels_alert_tint() {
        let mut tints = HashMap::new();
        tints.insert(2, AlertTint::Peak);
        let cards = build_network_channel_cards(
            &wire_channels(),
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &tints,
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards[0].alert_tint, None);
        assert_eq!(cards[1].alert_tint, Some(AlertTint::Peak));
    }

    #[test]
    fn network_card_joins_matching_telemetry_by_channel() {
        let telemetry = vec![mictrace_proto::TelemetryUpdate::new(
            "mock:demo".into(),
            0,
            Some(2),
            Some(60),
            Some(-50),
            None,
            Some(3),
            true,
        )];
        let cards = build_network_channel_cards(
            &wire_channels(),
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &telemetry,
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards[0].rf_a_dbm, None);
        assert_eq!(cards[0].battery, None);
        assert_eq!(cards[1].rf_a_dbm, Some(-50));
        assert_eq!(cards[1].rf_b_dbm, None);
        assert_eq!(cards[1].quality, Some(3));
        assert_eq!(cards[1].battery, Some(60));
        assert_eq!(cards[1].carrier, Some(true));
    }

    #[test]
    fn listen_selection_to_wire_round_trips_every_shape() {
        assert_eq!(
            listen_selection_to_wire(&ListenSelection::None),
            mictrace_proto::ListenSelection::None
        );
        assert_eq!(
            listen_selection_to_wire(&ListenSelection::solo(12)),
            mictrace_proto::ListenSelection::Solo(12)
        );
        let multi = ListenSelection::multi([(1, 1.0), (2, 0.5)]);
        let wire = listen_selection_to_wire(&multi);
        let mictrace_proto::ListenSelection::Multi(mut pairs) = wire else {
            panic!("expected Multi");
        };
        pairs.sort_by_key(|(channel, _)| *channel);
        assert_eq!(pairs, vec![(1, 1.0), (2, 0.5)]);
    }

    /// The "wire-selection round-trip" pure-part acceptance (TODO M4.8's
    /// test list): a grid solo click, run through the exact same
    /// `apply_solo_mode_click`/`apply_card_click` path server mode already
    /// uses, produces the `mictrace_proto::Command::Listen` payload the
    /// client would actually send.
    #[test]
    fn solo_click_path_produces_the_right_listen_command_payload() {
        let selection = apply_solo_mode_click(&ListenSelection::None, 5, true);
        let command = mictrace_proto::Command::Listen(listen_selection_to_wire(&selection));
        assert_eq!(
            command,
            mictrace_proto::Command::Listen(mictrace_proto::ListenSelection::Solo(5))
        );
    }

    #[test]
    fn timeline_points_from_network_maps_fields_and_places_by_index() {
        use mictrace_server::net::client_audio::{TimelineRow, TIMELINE_RING_LEN};
        let rows = vec![
            TimelineRow {
                index: 3,
                clock: 100,
                point: mictrace_proto::TimelineChannelPoint {
                    channel: 0,
                    rms_db: -20.0,
                    peak_db: -8.0,
                    fd_score: 42.0,
                },
            },
            TimelineRow {
                index: 4,
                clock: 200,
                point: mictrace_proto::TimelineChannelPoint {
                    channel: 0,
                    rms_db: -10.0,
                    peak_db: -2.0,
                    fd_score: 90.0,
                },
            },
        ];
        let mut out = Vec::new();
        timeline_points_from_network(&rows, &mut out);
        assert_eq!(out.len(), TIMELINE_RING_LEN);
        // Newest index (4) is 1 behind `end` (5) so it lands on the right
        // edge; index 3 is 2 behind, one slot to its left.
        assert_eq!(
            out[TIMELINE_RING_LEN - 2],
            TimelinePoint {
                rms_db: -20.0,
                peak_db: -8.0,
                fd_score: 42.0,
            }
        );
        assert_eq!(
            out[TIMELINE_RING_LEN - 1],
            TimelinePoint {
                rms_db: -10.0,
                peak_db: -2.0,
                fd_score: 90.0,
            }
        );
    }

    #[test]
    fn timeline_points_from_network_young_window_pads_left_and_keeps_newest_at_right_edge() {
        // A freshly connected/reconnected client has only received a
        // handful of rows — the window must still come back
        // TIMELINE_RING_LEN long, with the unrecorded past on the left
        // reading as silence and the newest row landing on the right edge
        // (index end - 1), never compacted toward the left.
        use mictrace_server::net::client_audio::{TimelineRow, TIMELINE_RING_LEN};
        let rows: Vec<TimelineRow> = (0..3)
            .map(|i| TimelineRow {
                index: i as u64,
                clock: i as u64,
                point: mictrace_proto::TimelineChannelPoint {
                    channel: 0,
                    rms_db: -20.0,
                    peak_db: -10.0,
                    fd_score: 10.0 + i as f32,
                },
            })
            .collect();
        let mut out = Vec::new();
        timeline_points_from_network(&rows, &mut out);
        assert_eq!(out.len(), TIMELINE_RING_LEN);
        assert!(out[..TIMELINE_RING_LEN - 3]
            .iter()
            .all(|p| *p == SILENT_TIMELINE_POINT));
        assert_eq!(out[TIMELINE_RING_LEN - 3].fd_score, 10.0);
        assert_eq!(out[TIMELINE_RING_LEN - 2].fd_score, 11.0);
        assert_eq!(out[TIMELINE_RING_LEN - 1].fd_score, 12.0);
    }

    #[test]
    fn timeline_points_from_network_index_gap_reads_as_silent_point_not_compacted() {
        // A lost 1 Hz TimelineBatch datagram must show up as a silent gap
        // at its own position in the window, not vanish and shift every
        // later point one slot to the left (which would compact the time
        // axis exactly like the bug this task fixes).
        use mictrace_server::net::client_audio::{TimelineRow, TIMELINE_RING_LEN};
        let missing_index = 150u64;
        let rows: Vec<TimelineRow> = (1..=TIMELINE_RING_LEN as u64)
            .filter(|&i| i != missing_index)
            .map(|i| TimelineRow {
                index: i,
                clock: i,
                point: mictrace_proto::TimelineChannelPoint {
                    channel: 0,
                    rms_db: -20.0,
                    peak_db: -10.0,
                    fd_score: i as f32,
                },
            })
            .collect();
        let mut out = Vec::new();
        timeline_points_from_network(&rows, &mut out);
        assert_eq!(out.len(), TIMELINE_RING_LEN);
        // Window spans indices 1..=TIMELINE_RING_LEN, so index i sits at
        // position i - 1.
        assert_eq!(
            out[(missing_index - 1) as usize],
            SILENT_TIMELINE_POINT,
            "lost datagram's slot must read silent, not be skipped"
        );
        assert_eq!(out[0].fd_score, 1.0);
        assert_eq!(
            out[TIMELINE_RING_LEN - 1].fd_score,
            TIMELINE_RING_LEN as f32
        );
        assert_eq!(
            out[(missing_index - 2) as usize].fd_score,
            missing_index as f32 - 1.0
        );
        assert_eq!(
            out[missing_index as usize].fd_score,
            missing_index as f32 + 1.0
        );
    }

    #[test]
    fn timeline_points_from_network_empty_input_yields_full_silent_window() {
        // Visually identical to a server session too young to have
        // recorded anything yet (`LatestTimeline::new`'s all-silent init).
        use mictrace_server::net::client_audio::TIMELINE_RING_LEN;
        let mut out = Vec::new();
        timeline_points_from_network(&[], &mut out);
        assert_eq!(out, vec![SILENT_TIMELINE_POINT; TIMELINE_RING_LEN]);
    }

    #[test]
    fn timeline_points_from_network_fd_amplitudes_matches_full_window_shape() {
        // A full TIMELINE_RING_LEN of received rows with no gaps is the
        // steady state `NetworkTimeline` reaches once connected that
        // long — the exact same fixed length
        // `LatestTimeline::snapshot_channel` always hands `fd_amplitudes`
        // in server mode. Feeding the client-rebuilt window and an
        // equivalent hand-built server-shaped window through
        // `fd_amplitudes` at the same width must produce identical output
        // — proving the client path is index-aligned and full-length, not
        // a compacted stretch, once `fd_amplitudes` re-decimates it.
        use mictrace_server::net::client_audio::{TimelineRow, TIMELINE_RING_LEN};
        let rows: Vec<TimelineRow> = (0..TIMELINE_RING_LEN as u64)
            .map(|i| TimelineRow {
                index: i,
                clock: i,
                point: mictrace_proto::TimelineChannelPoint {
                    channel: 0,
                    rms_db: -20.0,
                    peak_db: -10.0,
                    fd_score: (i % 17) as f32,
                },
            })
            .collect();
        let mut client_points = Vec::new();
        timeline_points_from_network(&rows, &mut client_points);

        let server_points: Vec<TimelinePoint> = rows
            .iter()
            .map(|row| TimelinePoint {
                rms_db: row.point.rms_db,
                peak_db: row.point.peak_db,
                fd_score: row.point.fd_score,
            })
            .collect();

        let width_px = 64;
        let mut client_out = Vec::new();
        let mut server_out = Vec::new();
        fd_amplitudes(&client_points, width_px, &mut client_out);
        fd_amplitudes(&server_points, width_px, &mut server_out);
        assert_eq!(client_out, server_out);
    }

    // --- TODO M4.21: client stopped-audio state ------------------------------

    fn connected(sample_rate: u32, audio_running: bool) -> ClientSessionState {
        ClientSessionState::Connected {
            server_name: Some("FOH".into()),
            sample_rate,
            clock: 0,
            audio_running,
            link_lost: false,
        }
    }

    #[test]
    fn client_audio_rate_is_some_only_when_connected_and_running() {
        assert_eq!(
            client_audio_rate(Some(&connected(48_000, true))),
            Some(48_000)
        );
        assert_eq!(client_audio_rate(Some(&connected(0, false))), None);
        // A running flag with a zero rate is never trusted.
        assert_eq!(client_audio_rate(Some(&connected(0, true))), None);
        assert_eq!(
            client_audio_rate(Some(&ClientSessionState::Connecting)),
            None
        );
        assert_eq!(client_audio_rate(None), None);
    }

    #[test]
    fn client_audio_stopped_is_only_connected_with_audio_off() {
        assert!(client_audio_stopped(Some(&connected(0, false))));
        assert!(!client_audio_stopped(Some(&connected(48_000, true))));
        assert!(!client_audio_stopped(Some(&ClientSessionState::Connecting)));
        assert!(!client_audio_stopped(Some(
            &ClientSessionState::Reconnecting {
                attempt: 1,
                last_error: String::new(),
            }
        )));
        assert!(!client_audio_stopped(None));
    }

    #[test]
    fn client_display_rate_is_none_when_stopped_and_unchanged_otherwise() {
        assert_eq!(client_display_rate(Some(&connected(0, false))), None);
        assert_eq!(
            client_display_rate(Some(&connected(44_100, true))),
            Some(44_100)
        );
        // Before/between connections the long-standing 48 kHz placeholder
        // stays, so a dropped link keeps reading stale.
        assert_eq!(
            client_display_rate(Some(&ClientSessionState::Connecting)),
            Some(48_000)
        );
        assert_eq!(client_display_rate(None), Some(48_000));
    }

    #[test]
    fn client_controls_for_each_combination_that_matters() {
        let all_on = ClientControls {
            listen: true,
            transport: true,
            replay_export: true,
            mark: true,
            ack: true,
        };
        // Connected and running, mark granted: everything on.
        assert_eq!(client_controls(true, true, true), all_on);
        // Connected and running, mark denied: only mark/ack off (M4.9).
        assert_eq!(
            client_controls(true, true, false),
            ClientControls {
                mark: false,
                ack: false,
                ..all_on
            }
        );
        // Connected and stopped: every session-bound control off, whatever
        // the denial state.
        let stopped = ClientControls {
            listen: false,
            transport: false,
            replay_export: false,
            mark: false,
            ack: false,
        };
        assert_eq!(client_controls(true, false, true), stopped);
        assert_eq!(client_controls(true, false, false), stopped);
        // Not connected (reconnecting): commands still queue, as before, but
        // transport/export need a live link.
        assert_eq!(
            client_controls(false, true, true),
            ClientControls {
                transport: false,
                replay_export: false,
                ..all_on
            }
        );
    }

    #[test]
    fn session_bound_commands_are_exactly_the_five_the_server_drops() {
        use mictrace_proto::Command;
        let range = mictrace_proto::TimeRange::new(0, 1);
        assert!(is_session_bound_command(&Command::Listen(
            mictrace_proto::ListenSelection::None
        )));
        assert!(is_session_bound_command(&Command::Transport(
            mictrace_proto::TransportCommand::Live
        )));
        assert!(is_session_bound_command(&Command::RequestReplay {
            channel: 0,
            range
        }));
        assert!(is_session_bound_command(&Command::MarkFault {
            channel: 0,
            range,
            class: None,
            note: None,
        }));
        assert!(is_session_bound_command(&Command::AckAlert {
            alert: 1,
            verdict: mictrace_proto::AckVerdict::Ack,
        }));
        assert!(!is_session_bound_command(&Command::SetMicCheck {
            channel: 0,
            state: mictrace_proto::CheckState::Attention,
        }));
        assert!(!is_session_bound_command(&Command::RequestActorPhoto {
            photo_id: 1
        }));
    }

    #[test]
    fn network_meters_stale_is_false_at_a_zero_rate() {
        // No audio, nothing to be late: neither with nor without a clock.
        assert!(!network_meters_stale(0, None, 0));
        assert!(!network_meters_stale(0, Some(u64::MAX), 0));
        // Running case unchanged.
        assert!(network_meters_stale(1_000, None, 48_000));
    }

    #[test]
    fn stopped_cards_have_empty_meters_and_are_never_stale() {
        // No batch (cleared by the epoch reset) and no audio rate.
        let cards = build_network_channel_cards(
            &wire_channels(),
            None,
            None,
            None,
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert_eq!(cards.len(), 2);
        for card in &cards {
            assert!(!card.stale, "stopped is not stale");
            assert_eq!(card.rms_db, FLOOR_DB);
        }
        // The same inputs while running read stale (unchanged behaviour).
        let running = build_network_channel_cards(
            &wire_channels(),
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        assert!(running.iter().all(|c| c.stale));
    }

    #[test]
    fn behind_label_at_a_zero_rate_states_no_time_and_does_not_divide() {
        assert_eq!(behind_label(123_456, 0), "--:--");
        // Running case unchanged.
        assert_eq!(behind_label(48_000 * 75, 48_000), "-01:15.0");
    }

    #[test]
    fn transport_strip_at_a_zero_rate_is_idle_not_live() {
        let live = build_transport_strip(snap(TransportState::Live, 1_000), 0, WINDOW_SECS);
        let replay = build_transport_strip(
            snap(
                TransportState::Replay {
                    cursor: 10,
                    playing: true,
                },
                1_000,
            ),
            0,
            WINDOW_SECS,
        );
        for vm in [&live, &replay] {
            assert!(!vm.in_replay && !vm.playing);
            assert_eq!(vm.cursor_label, "--:--");
            assert_eq!(vm.cursor_fraction, 1.0);
            assert_eq!(vm.recorded_fraction, 0.0);
        }
        // Running case unchanged.
        let vm = build_transport_strip(snap(TransportState::Live, 2 * WINDOW), RATE, WINDOW_SECS);
        assert_eq!(vm.cursor_label, "LIVE");
        assert_eq!(vm.recorded_fraction, 1.0);
    }

    #[test]
    fn scrub_helpers_at_a_zero_rate_return_sane_values() {
        assert_eq!(scrub_seek_sample(0.0, 5_000, 0, WINDOW_SECS), 5_000);
        assert_eq!(scrub_seek_sample(0.5, 5_000, 0, WINDOW_SECS), 5_000);
        assert_eq!(marker_fraction(10, 5_000, 0, WINDOW_SECS), 1.0);
        assert_eq!(
            export_range(snap(TransportState::Live, 5_000), 0, WINDOW_SECS),
            5_000..5_000
        );
        assert_eq!(
            drag_select_range(0.2, 0.8, 5_000, 0, WINDOW_SECS),
            5_000..5_000
        );
        // Running case unchanged.
        assert_eq!(scrub_seek_sample(1.0, WINDOW, RATE, WINDOW_SECS), WINDOW);
        assert_eq!(scrub_seek_sample(0.0, WINDOW, RATE, WINDOW_SECS), 0);
        assert_eq!(marker_fraction(WINDOW, WINDOW, RATE, WINDOW_SECS), 1.0);
        assert_eq!(
            export_range(snap(TransportState::Live, 2 * WINDOW), RATE, WINDOW_SECS),
            WINDOW..2 * WINDOW
        );
    }

    #[test]
    fn unpatched_flag_follows_the_live_patch_in_server_mode() {
        let mut cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::None,
            &HashMap::new(),
            &[],
            &HashMap::new(),
            &[],
            &mictrace_core::actor::ActorLibrary::default(),
        );
        let mut patch = mictrace_core::patch::Patch::new();
        patch.set(80, cards[0].channel as u16);
        mark_unpatched(&mut cards, &patch, 128);
        assert_eq!(cards[0].patch_state, PatchState::Patched);
        assert!(cards[1..]
            .iter()
            .all(|c| c.patch_state == PatchState::Unpatched));
        patch.unpatch_channel(cards[0].channel as u16);
        mark_unpatched(&mut cards, &patch, 128);
        assert!(cards.iter().all(|c| c.patch_state == PatchState::Unpatched));
    }

    #[test]
    fn card_patched_past_the_device_is_marked_missing_input_and_recomputed() {
        let mut cards = build_channel_cards(
            &channels(),
            &[],
            &ListenSelection::None,
            &HashMap::new(),
            &[],
            &HashMap::new(),
            &[],
            &mictrace_core::actor::ActorLibrary::default(),
        );
        let mut patch = mictrace_core::patch::Patch::new();
        patch.set(94, cards[0].channel as u16);
        patch.set(3, cards[1].channel as u16);
        // 64-input interface: input 95 (0-indexed 94) isn't there.
        mark_unpatched(&mut cards, &patch, 64);
        assert_eq!(cards[0].patch_state, PatchState::MissingInput(94));
        assert_eq!(cards[0].patch_state.label().as_deref(), Some("NO INPUT 95"));
        assert_eq!(cards[1].patch_state, PatchState::Patched);
        // The boundary: input 64 (0-indexed 63) exists on a 64-input device,
        // 0-indexed 64 doesn't.
        patch.set(63, cards[1].channel as u16);
        mark_unpatched(&mut cards, &patch, 64);
        assert_eq!(cards[1].patch_state, PatchState::Patched);
        patch.set(64, cards[1].channel as u16);
        mark_unpatched(&mut cards, &patch, 64);
        assert_eq!(cards[1].patch_state, PatchState::MissingInput(64));
        // Selecting a 128-input device recomputes to Patched.
        mark_unpatched(&mut cards, &patch, 128);
        assert_eq!(cards[0].patch_state, PatchState::Patched);
        assert_eq!(cards[1].patch_state, PatchState::Patched);
        assert_eq!(PatchState::Patched.label(), None);
        assert_eq!(PatchState::Unpatched.label().as_deref(), Some("UNPATCHED"));
    }

    #[test]
    fn unpatched_flag_follows_the_replicated_patch_in_client_mode() {
        let snapshots = [
            mictrace_proto::ChannelSnapshot::new(
                0,
                "A".into(),
                mictrace_proto::CheckState::Unchecked,
            ),
            mictrace_proto::ChannelSnapshot::new(
                1,
                "B".into(),
                mictrace_proto::CheckState::Unchecked,
            ),
        ];
        let mut cards = build_network_channel_cards(
            &snapshots,
            None,
            None,
            Some(48_000),
            &ListenSelection::None,
            &no_tints(),
            &[],
            &HashMap::new(),
            &[],
        );
        mark_unpatched_network(
            &mut cards,
            &[mictrace_proto::PatchEntry {
                device_input: 80,
                channel: 1,
            }],
        );
        assert_eq!(cards[0].patch_state, PatchState::Unpatched);
        // Patched to input 81 of an unknown-size server interface: the client
        // can't tell, so it reads as Patched.
        assert_eq!(cards[1].patch_state, PatchState::Patched);
    }
}
