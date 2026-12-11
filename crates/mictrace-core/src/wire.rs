//! Wire-format conversions between `mictrace-core`'s real domain types and
//! `mictrace-proto`'s wire mirrors (spec/03-network-protocol.md §3.3, TODO
//! M4.1's deferred "`From`/`TryFrom` glue ... is deliberately M4.5's job").
//!
//! Lives here — not in `mictrace-proto` (a leaf crate that must never depend
//! on `mictrace-core`, AGENTS.md's `proto ← core` dependency direction) and
//! not as free functions scattered across `mictrace-server`/`-desktop`
//! either. `mictrace-core` already depends on `mictrace-proto` (see its own
//! `Cargo.toml`), so this is the one crate every consumer of *both* types
//! (`mictrace-server`'s network runtime, `mictrace-desktop`'s `MictraceApp`,
//! and eventually `mictrace-ffi`) already has on its dependency graph —
//! putting the glue here means none of them have to reinvent it.
//!
//! ## Canonical ordering
//! [`build_state_snapshot`] sorts every list it assembles by id (channels,
//! patch entries by device input, alerts, marked events) so two sessions
//! holding logically-equal state produce byte-identical postcard encodings —
//! required for [`state_hash`]'s desync check to actually agree between
//! server and client (spec/03's state-hash check, TODO M4.5).
//! `AlertEngine::open_events()`/a project's channel `Vec` happen to already
//! be close to id/insertion order in practice, but sorting explicitly here
//! doesn't depend on that staying true.

use mictrace_proto as proto;

use crate::alerts;
use crate::groups;
use crate::marked_events;
use crate::mic_check;
use crate::patch;
use crate::project;
use crate::telemetry_cfg;

// --- AlertKind / LikelyCause / AlertStatus / AlertEvent ---------------------

pub fn alert_kind_to_proto(kind: alerts::AlertKind) -> proto::AlertKind {
    match kind {
        alerts::AlertKind::Peak => proto::AlertKind::Peak,
        alerts::AlertKind::Fd => proto::AlertKind::Fd,
        alerts::AlertKind::Silence => proto::AlertKind::Silence,
        alerts::AlertKind::Battery => proto::AlertKind::Battery,
        alerts::AlertKind::LowRf => proto::AlertKind::LowRf,
        alerts::AlertKind::Interference => proto::AlertKind::Interference,
    }
}

pub fn likely_cause_to_proto(cause: alerts::LikelyCause) -> proto::LikelyCause {
    match cause {
        alerts::LikelyCause::Unknown => proto::LikelyCause::Unknown,
        alerts::LikelyCause::RfLink => proto::LikelyCause::RfLink,
        alerts::LikelyCause::Hardware => proto::LikelyCause::Hardware,
    }
}

pub fn alert_status_to_proto(status: &alerts::AlertStatus) -> proto::AlertStatus {
    match status {
        alerts::AlertStatus::Active => proto::AlertStatus::Active,
        alerts::AlertStatus::Acked { by } => proto::AlertStatus::Acked { by: by.clone() },
        alerts::AlertStatus::Dismissed { by } => proto::AlertStatus::Dismissed { by: by.clone() },
        alerts::AlertStatus::Cleared => proto::AlertStatus::Cleared,
    }
}

/// `mictrace_core::alerts::AlertEvent` -> its wire mirror, field-for-field
/// (spec/04 §4.3).
pub fn alert_event_to_proto(event: &alerts::AlertEvent) -> proto::AlertEvent {
    proto::AlertEvent::new(
        event.id,
        alert_kind_to_proto(event.kind),
        event.channel,
        event.at,
        event.value,
        event.replay_range.clone().into(),
        likely_cause_to_proto(event.likely_cause),
        alert_status_to_proto(&event.status),
    )
}

/// The inverse of [`alert_kind_to_proto`] — needed by a *client's* alerts
/// rendering (TODO M4.8: the mirror's `StateSnapshot::alerts` are wire
/// `proto::AlertEvent`s, reused through the desktop app's existing
/// `alerts_panel` pure logic rather than a second wire-typed copy of it).
/// `None` for a wire variant this build doesn't recognize (`AlertKind` is
/// `#[non_exhaustive]`) — same "skip rather than guess" convention as
/// [`fault_class_from_proto`]; currently unreachable since the two enums
/// are variant-for-variant identical today.
pub fn alert_kind_from_proto(kind: proto::AlertKind) -> Option<alerts::AlertKind> {
    Some(match kind {
        proto::AlertKind::Peak => alerts::AlertKind::Peak,
        proto::AlertKind::Fd => alerts::AlertKind::Fd,
        proto::AlertKind::Silence => alerts::AlertKind::Silence,
        proto::AlertKind::Battery => alerts::AlertKind::Battery,
        proto::AlertKind::LowRf => alerts::AlertKind::LowRf,
        proto::AlertKind::Interference => alerts::AlertKind::Interference,
        _ => return None,
    })
}

/// The inverse of [`likely_cause_to_proto`]. Unlike [`alert_kind_from_proto`]
/// this can't fail: `LikelyCause::Unknown` is already the correct fallback
/// for a wire variant this build predates, so an unrecognized value just
/// degrades to "unknown cause" — a client-side display label, never fed
/// back into alarm logic.
pub fn likely_cause_from_proto(cause: proto::LikelyCause) -> alerts::LikelyCause {
    match cause {
        proto::LikelyCause::Unknown => alerts::LikelyCause::Unknown,
        proto::LikelyCause::RfLink => alerts::LikelyCause::RfLink,
        proto::LikelyCause::Hardware => alerts::LikelyCause::Hardware,
        _ => alerts::LikelyCause::Unknown,
    }
}

/// The inverse of [`alert_status_to_proto`]. `None` for a wire variant this
/// build doesn't recognize, same convention as [`alert_kind_from_proto`].
pub fn alert_status_from_proto(status: &proto::AlertStatus) -> Option<alerts::AlertStatus> {
    Some(match status {
        proto::AlertStatus::Active => alerts::AlertStatus::Active,
        proto::AlertStatus::Acked { by } => alerts::AlertStatus::Acked { by: by.clone() },
        proto::AlertStatus::Dismissed { by } => alerts::AlertStatus::Dismissed { by: by.clone() },
        proto::AlertStatus::Cleared => alerts::AlertStatus::Cleared,
        _ => return None,
    })
}

/// The inverse of [`alert_event_to_proto`] — a connected *client's* mirror
/// (`mictrace_server::net::client_session::ClientMirror`) only ever holds
/// wire `proto::AlertEvent`s, and `mictrace-desktop`'s alerts panel (spec/05
/// §5.8, TODO M4.8's client-mode rendering) already has pure, tested logic
/// (`alerts_panel::build_alert_rows`/`card_tints`) built against the real
/// `alerts::AlertEvent` — converting back to it here means that logic is
/// reused verbatim instead of duplicated against the wire shape. `None`
/// (skip the row entirely, never guess) when `kind`/`status` don't decode.
pub fn alert_event_from_proto(event: &proto::AlertEvent) -> Option<alerts::AlertEvent> {
    Some(alerts::AlertEvent {
        id: event.id,
        kind: alert_kind_from_proto(event.kind)?,
        channel: event.channel,
        at: event.at,
        value: event.value,
        replay_range: event.replay_range.into(),
        likely_cause: likely_cause_from_proto(event.likely_cause),
        status: alert_status_from_proto(&event.status)?,
    })
}

// --- FaultClass --------------------------------------------------------------

pub fn fault_class_to_proto(class: marked_events::FaultClass) -> proto::FaultClass {
    match class {
        marked_events::FaultClass::SolderIntermittent => proto::FaultClass::SolderIntermittent,
        marked_events::FaultClass::CableStrain => proto::FaultClass::CableStrain,
        marked_events::FaultClass::ConnectorOxidation => proto::FaultClass::ConnectorOxidation,
        marked_events::FaultClass::LavMicrophonics => proto::FaultClass::LavMicrophonics,
        marked_events::FaultClass::LooseCapsule => proto::FaultClass::LooseCapsule,
        marked_events::FaultClass::Moisture => proto::FaultClass::Moisture,
        marked_events::FaultClass::Condensation => proto::FaultClass::Condensation,
        marked_events::FaultClass::RfCompander => proto::FaultClass::RfCompander,
        marked_events::FaultClass::RfHit => proto::FaultClass::RfHit,
        marked_events::FaultClass::TxLimiter => proto::FaultClass::TxLimiter,
        marked_events::FaultClass::SquelchMute => proto::FaultClass::SquelchMute,
        marked_events::FaultClass::CapsuleAging => proto::FaultClass::CapsuleAging,
        marked_events::FaultClass::DiaphragmFatigue => proto::FaultClass::DiaphragmFatigue,
        marked_events::FaultClass::ResonanceDrift => proto::FaultClass::ResonanceDrift,
    }
}

/// The inverse of [`fault_class_to_proto`] — needed for `Command::MarkFault`
/// decoding (a client's wire `FaultClass` has to become a real
/// `marked_events::FaultClass` before `MarkedEvent::create` can use it).
/// Returns `None` for a wire variant this build doesn't recognize rather
/// than panicking or silently picking an arbitrary class — currently
/// unreachable (the two enums are variant-for-variant identical today), but
/// `proto::FaultClass` is `#[non_exhaustive]` so a future proto-side
/// addition must still compile here.
pub fn fault_class_from_proto(class: proto::FaultClass) -> Option<marked_events::FaultClass> {
    Some(match class {
        proto::FaultClass::SolderIntermittent => marked_events::FaultClass::SolderIntermittent,
        proto::FaultClass::CableStrain => marked_events::FaultClass::CableStrain,
        proto::FaultClass::ConnectorOxidation => marked_events::FaultClass::ConnectorOxidation,
        proto::FaultClass::LavMicrophonics => marked_events::FaultClass::LavMicrophonics,
        proto::FaultClass::LooseCapsule => marked_events::FaultClass::LooseCapsule,
        proto::FaultClass::Moisture => marked_events::FaultClass::Moisture,
        proto::FaultClass::Condensation => marked_events::FaultClass::Condensation,
        proto::FaultClass::RfCompander => marked_events::FaultClass::RfCompander,
        proto::FaultClass::RfHit => marked_events::FaultClass::RfHit,
        proto::FaultClass::TxLimiter => marked_events::FaultClass::TxLimiter,
        proto::FaultClass::SquelchMute => marked_events::FaultClass::SquelchMute,
        proto::FaultClass::CapsuleAging => marked_events::FaultClass::CapsuleAging,
        proto::FaultClass::DiaphragmFatigue => marked_events::FaultClass::DiaphragmFatigue,
        proto::FaultClass::ResonanceDrift => marked_events::FaultClass::ResonanceDrift,
        _ => return None,
    })
}

// --- FeatureSample / MarkedEvent --------------------------------------------

pub fn feature_sample_to_proto(sample: marked_events::FeatureSample) -> proto::FeatureSample {
    proto::FeatureSample {
        at: sample.at,
        rms_db: sample.rms_db,
        peak_db: sample.peak_db,
        fd_score: sample.fd_score,
        moisture: sample.moisture,
        click_rate: sample.click_rate,
        hf_ratio: sample.hf_ratio,
        dropout: sample.dropout,
        dc_offset: sample.dc_offset,
        mute_stuck: sample.mute_stuck,
        lf_thump: sample.lf_thump,
        click_low: sample.click_low,
        rattle: sample.rattle,
        env_ceiling: sample.env_ceiling,
    }
}

/// `mictrace_core::marked_events::MarkedEvent` -> its wire mirror.
/// `features` flattens `FeatureSlice { samples }` to a plain `Vec` (spec/04
/// §4.8, matching [`proto::MarkedEvent::features`]'s own doc comment).
pub fn marked_event_to_proto(event: &marked_events::MarkedEvent) -> proto::MarkedEvent {
    proto::MarkedEvent::new(
        event.id,
        event.channel,
        event.mic,
        event.range.clone().into(),
        event.class.map(fault_class_to_proto),
        event
            .features
            .samples
            .iter()
            .copied()
            .map(feature_sample_to_proto)
            .collect(),
        event.author.clone(),
        event.at,
        event.note,
    )
}

// --- Channel / Patch ---------------------------------------------------------

/// `mictrace_core::mic_check::CheckState` -> its wire mirror.
pub fn mic_check_state_to_proto(state: &mic_check::CheckState) -> proto::CheckState {
    match state {
        mic_check::CheckState::Unchecked => proto::CheckState::Unchecked,
        mic_check::CheckState::Checked { by, at } => proto::CheckState::Checked {
            by: by.clone(),
            at: *at,
        },
        mic_check::CheckState::Attention => proto::CheckState::Attention,
    }
}

/// The inverse of [`mic_check_state_to_proto`]. `proto::CheckState` is
/// `#[non_exhaustive]`; a future variant this build predates degrades to
/// `Unchecked` -- the safest of the three states to assume (never claims a
/// mic was verified when it wasn't), same "skip rather than guess"
/// convention [`fault_class_from_proto`] already follows.
pub fn mic_check_state_from_proto(state: &proto::CheckState) -> mic_check::CheckState {
    match state {
        proto::CheckState::Unchecked => mic_check::CheckState::Unchecked,
        proto::CheckState::Checked { by, at } => mic_check::CheckState::Checked {
            by: by.clone(),
            at: *at,
        },
        proto::CheckState::Attention => mic_check::CheckState::Attention,
        _ => mic_check::CheckState::Unchecked,
    }
}

/// `mictrace_core::actor::ActorProfile` -> its wire mirror.
pub fn actor_profile_to_proto(actor: &crate::actor::ActorProfile) -> proto::ActorProfileEntry {
    proto::ActorProfileEntry::new(
        actor.name.clone(),
        actor.role.clone(),
        actor.pronouns.clone(),
        actor.photo.clone(),
    )
}

/// Opaque version id for the headshot at `relative` (spec/03 §3.2 "Actor
/// photo transfer"): SHA-256 over the project-relative path, byte length and
/// modification time, truncated to the first 8 bytes little-endian like
/// [`state_hash`]. It identifies a *version of the file*, not its pixels —
/// the point is a stat-only key that changes whenever the file is replaced
/// (`actor_photo::copy_into_project_dir` never overwrites, so in practice a
/// path is immutable) without reading or decoding anything on the
/// per-frame snapshot path. Clients treat it as an opaque cache key.
pub fn photo_version_id(relative: &str, len: u64, modified_unix_nanos: u128) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(relative.as_bytes());
    hasher.update([0u8]);
    hasher.update(len.to_le_bytes());
    hasher.update(modified_unix_nanos.to_le_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 digest is 32 bytes"))
}

/// The inverse of [`actor_profile_to_proto`] — infallible, same "no
/// fallible sub-conversions" shape as `binding_entry_from_proto`. `notes`
/// isn't part of the wire shape (a client mirror has no `Notebook` of its
/// own to resolve ids against yet) so it always comes back empty; the
/// `photo` path round-trips as plain metadata (a client can't resolve it
/// itself — it fetches pixels by `photo_id` instead, which is deliberately
/// dropped here: the server recomputes it from the file it holds).
pub fn actor_profile_from_proto(entry: &proto::ActorProfileEntry) -> crate::actor::ActorProfile {
    crate::actor::ActorProfile {
        name: entry.name.clone(),
        role: entry.role.clone(),
        photo: entry.photo.clone(),
        pronouns: entry.pronouns.clone(),
        notes: Vec::new(),
    }
}

/// `mictrace_core::project::ChannelEntry` -> its wire mirror.
///
/// `actor` is the **already-resolved** profile for this channel's
/// `actor_link`, passed in rather than looked up here (TODO X.31): the
/// `ActorLibrary` itself is project-only and never rides the wire (spec/05
/// §5.11's server-mode-only scope), so what a client receives is the
/// rendered identity, not a library id it has no table to resolve. Callers
/// holding a library get this from
/// `crate::actor::ActorLibrary::profile_for(entry.actor_link)`;
/// [`build_state_snapshot`] does it for every channel at once.
pub fn channel_snapshot(
    entry: &project::ChannelEntry,
    actor: Option<&crate::actor::ActorProfile>,
) -> proto::ChannelSnapshot {
    proto::ChannelSnapshot::new(
        entry.id,
        entry.name.clone(),
        mic_check_state_to_proto(&entry.mic_check),
    )
    .with_actor(actor.map(actor_profile_to_proto))
    .with_spare(actor.is_some() && entry.spare)
}

pub fn patch_entry_to_proto(entry: patch::PatchEntry) -> proto::PatchEntry {
    proto::PatchEntry {
        device_input: entry.device_input,
        channel: entry.channel,
    }
}

/// `mictrace_proto::ChannelSnapshot` -> `mictrace_core::project::ChannelEntry`.
/// `mic_check` now round-trips (TODO M5.10 -- it used to be dropped here,
/// back when `mictrace-core` had nowhere to put it); `mic_link` (spec/04
/// §4.7, TODO M5.7) still isn't part of `proto::ChannelSnapshot` at all --
/// syncing it to clients over the network stayed out of scope at M5.7's
/// data-model-plus-drift-detection task, so a client-side `ChannelEntry`
/// built from a snapshot is always unlinked.
///
/// `actor_link` is unset for the same reason as of TODO X.31: a link is an
/// index into the server's project-only `ActorLibrary`, which no client
/// holds, so there is nothing here to point it at. The actor identity
/// itself is *not* lost -- it rides the snapshot as a resolved
/// `ActorProfileEntry` and every client-mode surface renders straight from
/// that (`viewmodel::build_network_cards`, `app.rs::open_actor_edit`'s
/// client branch), never from this converted entry, whose consumers
/// (`app.rs::mic_check_channels`) only need id/name/mic_check.
pub fn channel_entry_from_proto(snapshot: &proto::ChannelSnapshot) -> project::ChannelEntry {
    project::ChannelEntry {
        id: snapshot.id,
        name: snapshot.name.clone(),
        mic_link: None,
        mic_check: mic_check_state_from_proto(&snapshot.mic_check),
        actor_link: None,
        spare: false,
    }
}

// --- Telemetry sources / bindings -------------------------------------------

pub fn shure_slp_family_to_proto(family: telemetry_cfg::ShureSlpFamily) -> proto::ShureSlpFamily {
    match family {
        telemetry_cfg::ShureSlpFamily::UlxQlx => proto::ShureSlpFamily::UlxQlx,
        telemetry_cfg::ShureSlpFamily::Ad => proto::ShureSlpFamily::Ad,
        telemetry_cfg::ShureSlpFamily::Slx => proto::ShureSlpFamily::Slx,
    }
}

/// The inverse of [`shure_slp_family_to_proto`]. `None` for a wire variant
/// this build doesn't recognize, same "skip rather than guess" convention as
/// [`fault_class_from_proto`].
pub fn shure_slp_family_from_proto(
    family: proto::ShureSlpFamily,
) -> Option<telemetry_cfg::ShureSlpFamily> {
    Some(match family {
        proto::ShureSlpFamily::UlxQlx => telemetry_cfg::ShureSlpFamily::UlxQlx,
        proto::ShureSlpFamily::Ad => telemetry_cfg::ShureSlpFamily::Ad,
        proto::ShureSlpFamily::Slx => telemetry_cfg::ShureSlpFamily::Slx,
        _ => return None,
    })
}

pub fn sennheiser_ssc_family_to_proto(
    family: telemetry_cfg::SennheiserSscFamily,
) -> proto::SennheiserSscFamily {
    match family {
        telemetry_cfg::SennheiserSscFamily::EwDx => proto::SennheiserSscFamily::EwDx,
        telemetry_cfg::SennheiserSscFamily::Digital6000 => proto::SennheiserSscFamily::Digital6000,
    }
}

/// The inverse of [`sennheiser_ssc_family_to_proto`]. `None` for a wire
/// variant this build doesn't recognize, same convention as
/// [`shure_slp_family_from_proto`].
pub fn sennheiser_ssc_family_from_proto(
    family: proto::SennheiserSscFamily,
) -> Option<telemetry_cfg::SennheiserSscFamily> {
    Some(match family {
        proto::SennheiserSscFamily::EwDx => telemetry_cfg::SennheiserSscFamily::EwDx,
        proto::SennheiserSscFamily::Digital6000 => telemetry_cfg::SennheiserSscFamily::Digital6000,
        _ => return None,
    })
}

pub fn telemetry_source_kind_to_proto(
    kind: &telemetry_cfg::TelemetrySourceKind,
) -> proto::TelemetrySourceKind {
    match kind {
        telemetry_cfg::TelemetrySourceKind::MockDemo { channels } => {
            proto::TelemetrySourceKind::MockDemo {
                channels: *channels,
            }
        }
        telemetry_cfg::TelemetrySourceKind::ShureSlp {
            host,
            port,
            family,
            channels,
        } => proto::TelemetrySourceKind::ShureSlp {
            host: host.clone(),
            port: *port,
            family: shure_slp_family_to_proto(*family),
            channels: *channels,
        },
        telemetry_cfg::TelemetrySourceKind::SennheiserSsc {
            host,
            port,
            family,
            channels,
        } => proto::TelemetrySourceKind::SennheiserSsc {
            host: host.clone(),
            port: *port,
            family: sennheiser_ssc_family_to_proto(*family),
            channels: *channels,
        },
    }
}

/// The inverse of [`telemetry_source_kind_to_proto`]. `None` for a wire
/// variant (or family) this build doesn't recognize, same "skip rather than
/// guess" convention as [`fault_class_from_proto`] — `proto::
/// TelemetrySourceKind` is `#[non_exhaustive]`, so a future proto-side
/// addition must still compile here.
pub fn telemetry_source_kind_from_proto(
    kind: &proto::TelemetrySourceKind,
) -> Option<telemetry_cfg::TelemetrySourceKind> {
    Some(match kind {
        proto::TelemetrySourceKind::MockDemo { channels } => {
            telemetry_cfg::TelemetrySourceKind::MockDemo {
                channels: *channels,
            }
        }
        proto::TelemetrySourceKind::ShureSlp {
            host,
            port,
            family,
            channels,
        } => telemetry_cfg::TelemetrySourceKind::ShureSlp {
            host: host.clone(),
            port: *port,
            family: shure_slp_family_from_proto(*family)?,
            channels: *channels,
        },
        proto::TelemetrySourceKind::SennheiserSsc {
            host,
            port,
            family,
            channels,
        } => telemetry_cfg::TelemetrySourceKind::SennheiserSsc {
            host: host.clone(),
            port: *port,
            family: sennheiser_ssc_family_from_proto(*family)?,
            channels: *channels,
        },
        _ => return None,
    })
}

/// `mictrace_core::telemetry_cfg::TelemetrySourceConfig` -> its wire mirror.
pub fn telemetry_source_config_to_proto(
    config: &telemetry_cfg::TelemetrySourceConfig,
) -> proto::TelemetrySourceEntry {
    proto::TelemetrySourceEntry::new(
        config.source_id.clone(),
        config.label.clone(),
        telemetry_source_kind_to_proto(&config.kind),
    )
}

/// The inverse of [`telemetry_source_config_to_proto`]. `None` if `kind`
/// doesn't decode (`telemetry_source_kind_from_proto`'s own doc comment).
pub fn telemetry_source_config_from_proto(
    entry: &proto::TelemetrySourceEntry,
) -> Option<telemetry_cfg::TelemetrySourceConfig> {
    Some(telemetry_cfg::TelemetrySourceConfig {
        source_id: entry.source_id.clone(),
        label: entry.label.clone(),
        kind: telemetry_source_kind_from_proto(&entry.kind)?,
    })
}

/// `mictrace_core::telemetry_cfg::BindingEntry` -> its wire mirror.
pub fn binding_entry_to_proto(entry: &telemetry_cfg::BindingEntry) -> proto::ReceiverBindingEntry {
    proto::ReceiverBindingEntry {
        channel: entry.channel,
        source_id: entry.source_id.clone(),
        rx_channel: entry.rx_channel,
    }
}

/// The inverse of [`binding_entry_to_proto`] — infallible, unlike most of
/// this module's other `_from_proto` conversions: every field here is
/// already a plain `String`/`u16`/[`patch::ChannelId`], nothing to fail to
/// decode.
pub fn binding_entry_from_proto(
    entry: &proto::ReceiverBindingEntry,
) -> telemetry_cfg::BindingEntry {
    telemetry_cfg::BindingEntry {
        channel: entry.channel,
        source_id: entry.source_id.clone(),
        rx_channel: entry.rx_channel,
    }
}

// --- Groups (spec/04 §4.1, TODO M5.9) ---------------------------------------

pub fn group_color_to_proto(color: groups::GroupColor) -> proto::GroupColor {
    proto::GroupColor::new(color.r, color.g, color.b, color.a)
}

pub fn group_color_from_proto(color: proto::GroupColor) -> groups::GroupColor {
    groups::GroupColor::new(color.r, color.g, color.b, color.a)
}

/// `mictrace_core::groups::Group` -> its wire mirror, field-for-field.
pub fn group_to_proto(group: &groups::Group) -> proto::GroupEntry {
    proto::GroupEntry::new(
        group.id,
        group.name.clone(),
        group_color_to_proto(group.color),
        group.members.clone(),
    )
}

/// The inverse of [`group_to_proto`] — infallible: every field is already a
/// plain `String`/`u8`/[`patch::ChannelId`], nothing to fail to decode
/// (same "no fallible sub-conversions" shape as
/// [`binding_entry_from_proto`]).
pub fn group_from_proto(entry: &proto::GroupEntry) -> groups::Group {
    groups::Group {
        id: entry.id,
        name: entry.name.clone(),
        color: group_color_from_proto(entry.color),
        members: entry.members.clone(),
    }
}

// --- Notebook (spec/04 §4.1, spec/05 §5.7, TODO M5.11) ----------------------

pub fn note_target_to_proto(target: crate::notebook::NoteTarget) -> proto::NoteTarget {
    match target {
        crate::notebook::NoteTarget::Show => proto::NoteTarget::Show,
        crate::notebook::NoteTarget::Channel(id) => proto::NoteTarget::Channel(id),
        // `mictrace_core::notebook::ActorId` is `ChannelId` (`u16`, today
        // always a channel's own id — that module's doc comment); the wire
        // `ActorId` placeholder is a wider `u32` for future headroom, so
        // this widening is always exact.
        crate::notebook::NoteTarget::Actor(id) => proto::NoteTarget::Actor(id.into()),
    }
}

/// The inverse of [`note_target_to_proto`]. `None` for a wire variant this
/// build doesn't recognize (`proto::NoteTarget` is `#[non_exhaustive]`) or
/// an `Actor` id too wide to fit `mictrace_core::notebook::ActorId`'s
/// narrower `u16` (never produced by [`note_target_to_proto`] itself, but a
/// peer running a future build could send one) — same "skip rather than
/// guess" convention [`fault_class_from_proto`] already follows.
pub fn note_target_from_proto(target: proto::NoteTarget) -> Option<crate::notebook::NoteTarget> {
    Some(match target {
        proto::NoteTarget::Show => crate::notebook::NoteTarget::Show,
        proto::NoteTarget::Channel(id) => crate::notebook::NoteTarget::Channel(id),
        proto::NoteTarget::Actor(id) => crate::notebook::NoteTarget::Actor(u16::try_from(id).ok()?),
        _ => return None,
    })
}

/// `mictrace_core::notebook::NotebookEntry` -> its wire mirror.
pub fn notebook_entry_to_proto(entry: &crate::notebook::NotebookEntry) -> proto::NotebookEntry {
    proto::NotebookEntry::new(
        entry.id,
        entry.at,
        entry.author.clone(),
        entry.text.clone(),
        entry.tags.clone(),
        entry.auto,
        note_target_to_proto(entry.target),
        entry.mic_asset,
    )
}

/// The inverse of [`notebook_entry_to_proto`] — needed by a connected
/// client's `ClientMirror` (`mictrace_server::net::client_session`) to
/// render the Notebook window from `DeltaPayload::NotebookEntryAdded`/
/// `StateSnapshot::notebook_entries`. `None` (skip the entry entirely,
/// never guess) when `target` doesn't decode, same convention
/// [`alert_event_from_proto`] already follows.
pub fn notebook_entry_from_proto(
    entry: &proto::NotebookEntry,
) -> Option<crate::notebook::NotebookEntry> {
    Some(crate::notebook::NotebookEntry {
        id: entry.id,
        at: entry.at,
        author: entry.author.clone(),
        text: entry.text.clone(),
        tags: entry.tags.clone(),
        auto: entry.auto,
        target: note_target_from_proto(entry.target)?,
        mic_asset: entry.mic_asset,
    })
}

// --- StateSnapshot -----------------------------------------------------------

/// Assembles a wire [`proto::StateSnapshot`] from the live state, in
/// canonical (id-sorted) order — see this module's doc comment. `alerts` is
/// meant to be `AlertEngine::open_events()` (spec/03's `Welcome`/snapshot
/// only ever carries not-yet-`Cleared` alerts, matching
/// [`proto::StateSnapshot::alerts`]'s own doc comment). `telemetry_sources`/
/// `bindings` are `Project::telemetry_sources`/`Project::bindings` (TODO
/// M5.4) — canonically sorted by `source_id`/`channel` respectively, same
/// "shuffled input, byte-identical output" guarantee every other list here
/// gets, and folded into [`state_hash`] like everything else this function
/// assembles. `groups` is `Project::groups` (spec/04 §4.1, TODO M5.9),
/// canonically sorted by id, same treatment. `notebook` is
/// `Project::notebook`'s entries (spec/04 §4.1, TODO M5.11), canonically
/// sorted by id (creation order — entries are never reordered/edited after
/// the fact, so id order and reverse-chronological-by-`at` order usually
/// coincide, but sorting by id here is what makes the *canonical wire
/// encoding* deterministic regardless of the caller's storage order, same
/// reasoning every other list here gets).
#[allow(clippy::too_many_arguments)]
pub fn build_state_snapshot<'a>(
    channels: &[project::ChannelEntry],
    patch: &patch::Patch,
    alerts: impl Iterator<Item = &'a alerts::AlertEvent>,
    marked_events: &[marked_events::MarkedEvent],
    telemetry_sources: &[telemetry_cfg::TelemetrySourceConfig],
    bindings: &telemetry_cfg::BindingTable,
    groups: &[groups::Group],
    notebook: &[crate::notebook::NotebookEntry],
    actor_library: &crate::actor::ActorLibrary,
) -> proto::StateSnapshot {
    let mut channel_snapshots: Vec<proto::ChannelSnapshot> = channels
        .iter()
        .map(|entry| channel_snapshot(entry, actor_library.profile_for(entry.actor_link)))
        .collect();
    channel_snapshots.sort_by_key(|c| c.id);

    let mut patch_entries: Vec<proto::PatchEntry> = patch
        .entries()
        .iter()
        .copied()
        .map(patch_entry_to_proto)
        .collect();
    patch_entries.sort_by_key(|e| e.device_input);

    let mut alert_snapshots: Vec<proto::AlertEvent> = alerts.map(alert_event_to_proto).collect();
    alert_snapshots.sort_by_key(|e| e.id);

    let mut marked_event_snapshots: Vec<proto::MarkedEvent> =
        marked_events.iter().map(marked_event_to_proto).collect();
    marked_event_snapshots.sort_by_key(|e| e.id);

    let mut telemetry_source_entries: Vec<proto::TelemetrySourceEntry> = telemetry_sources
        .iter()
        .map(telemetry_source_config_to_proto)
        .collect();
    telemetry_source_entries.sort_by(|a, b| a.source_id.cmp(&b.source_id));

    let mut binding_entries: Vec<proto::ReceiverBindingEntry> = bindings
        .entries()
        .iter()
        .map(binding_entry_to_proto)
        .collect();
    binding_entries.sort_by_key(|e| e.channel);

    let mut group_entries: Vec<proto::GroupEntry> = groups.iter().map(group_to_proto).collect();
    group_entries.sort_by_key(|g| g.id);

    let mut notebook_entries: Vec<proto::NotebookEntry> =
        notebook.iter().map(notebook_entry_to_proto).collect();
    notebook_entries.sort_by_key(|e| e.id);

    proto::StateSnapshot::new(
        channel_snapshots,
        patch_entries,
        alert_snapshots,
        marked_event_snapshots,
        telemetry_source_entries,
        binding_entries,
        group_entries,
    )
    .with_notebook_entries(notebook_entries)
}

/// SHA-256 over the postcard encoding of a canonically-ordered
/// `StateSnapshot` (see [`build_state_snapshot`]), truncated to its first 8
/// bytes as a little-endian `u64` (spec/03's state-hash desync check, TODO
/// M4.5). A truncated hash is plenty for "did the server and this client's
/// mirror diverge" — this isn't a security boundary, just a change
/// detector — and fitting it in a plain `u64` lets it ride the existing
/// tagged-envelope `DeltaPayload` machinery (`DeltaPayload::StateHash`)
/// without a new byte-vector wire type.
///
/// Cost: rebuilding the canonical snapshot and hashing it at the ~5 s
/// broadcast cadence `MictraceApp` uses (TODO M4.5) is cheap relative to a
/// UI frame budget even at the 128-channel ceiling plus a realistic number
/// of open alerts/marks — a handful of small `Vec` allocations, an id sort,
/// one postcard encode, and one SHA-256 over (at most) a few tens of KB, not
/// a per-tick or even per-frame cost.
///
/// Changing this truncation/byte-order choice is a wire-visible break
/// (every already-deployed client's hash would stop agreeing with a server
/// on the new build) — don't, without bumping `PROTO_VER`.
pub fn state_hash(snapshot: &proto::StateSnapshot) -> u64 {
    use sha2::{Digest, Sha256};
    let bytes = postcard::to_allocvec(snapshot).expect("StateSnapshot always encodes");
    let digest = Sha256::digest(&bytes);
    u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 digest is 32 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_channel(id: u16, name: &str) -> project::ChannelEntry {
        project::ChannelEntry {
            id,
            name: name.to_string(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        }
    }

    #[test]
    fn photo_version_id_changes_with_any_input() {
        let base = photo_version_id("actors/anna.jpg", 1000, 5);
        assert_eq!(base, photo_version_id("actors/anna.jpg", 1000, 5));
        assert_ne!(base, photo_version_id("actors/bob.jpg", 1000, 5));
        assert_ne!(base, photo_version_id("actors/anna.jpg", 1001, 5));
        assert_ne!(base, photo_version_id("actors/anna.jpg", 1000, 6));
    }

    #[test]
    fn alert_kind_covers_every_variant() {
        assert_eq!(
            alert_kind_to_proto(alerts::AlertKind::Peak),
            proto::AlertKind::Peak
        );
        assert_eq!(
            alert_kind_to_proto(alerts::AlertKind::Fd),
            proto::AlertKind::Fd
        );
        assert_eq!(
            alert_kind_to_proto(alerts::AlertKind::Silence),
            proto::AlertKind::Silence
        );
        assert_eq!(
            alert_kind_to_proto(alerts::AlertKind::Battery),
            proto::AlertKind::Battery
        );
        assert_eq!(
            alert_kind_to_proto(alerts::AlertKind::LowRf),
            proto::AlertKind::LowRf
        );
        assert_eq!(
            alert_kind_to_proto(alerts::AlertKind::Interference),
            proto::AlertKind::Interference
        );
    }

    #[test]
    fn likely_cause_covers_every_variant() {
        assert_eq!(
            likely_cause_to_proto(alerts::LikelyCause::Unknown),
            proto::LikelyCause::Unknown
        );
        assert_eq!(
            likely_cause_to_proto(alerts::LikelyCause::RfLink),
            proto::LikelyCause::RfLink
        );
        assert_eq!(
            likely_cause_to_proto(alerts::LikelyCause::Hardware),
            proto::LikelyCause::Hardware
        );
    }

    #[test]
    fn alert_status_covers_every_variant() {
        assert_eq!(
            alert_status_to_proto(&alerts::AlertStatus::Active),
            proto::AlertStatus::Active
        );
        assert_eq!(
            alert_status_to_proto(&alerts::AlertStatus::Acked { by: "a".into() }),
            proto::AlertStatus::Acked { by: "a".into() }
        );
        assert_eq!(
            alert_status_to_proto(&alerts::AlertStatus::Dismissed { by: "b".into() }),
            proto::AlertStatus::Dismissed { by: "b".into() }
        );
        assert_eq!(
            alert_status_to_proto(&alerts::AlertStatus::Cleared),
            proto::AlertStatus::Cleared
        );
    }

    #[test]
    fn alert_event_converts_every_field() {
        let event = alerts::AlertEvent {
            id: 3,
            kind: alerts::AlertKind::Fd,
            channel: 5,
            at: 1_000,
            value: 72.0,
            replay_range: 500..1_500,
            likely_cause: alerts::LikelyCause::Hardware,
            status: alerts::AlertStatus::Acked { by: "Cole".into() },
        };
        let wire = alert_event_to_proto(&event);
        assert_eq!(wire.id, 3);
        assert_eq!(wire.kind, proto::AlertKind::Fd);
        assert_eq!(wire.channel, 5);
        assert_eq!(wire.at, 1_000);
        assert_eq!(wire.value, 72.0);
        assert_eq!(wire.replay_range, proto::TimeRange::new(500, 1_500));
        assert_eq!(wire.likely_cause, proto::LikelyCause::Hardware);
        assert_eq!(wire.status, proto::AlertStatus::Acked { by: "Cole".into() });
    }

    #[test]
    fn alert_kind_round_trips_every_variant() {
        for kind in [
            alerts::AlertKind::Peak,
            alerts::AlertKind::Fd,
            alerts::AlertKind::Silence,
            alerts::AlertKind::Battery,
            alerts::AlertKind::LowRf,
            alerts::AlertKind::Interference,
        ] {
            assert_eq!(alert_kind_from_proto(alert_kind_to_proto(kind)), Some(kind));
        }
    }

    #[test]
    fn likely_cause_round_trips_every_variant() {
        for cause in [
            alerts::LikelyCause::Unknown,
            alerts::LikelyCause::RfLink,
            alerts::LikelyCause::Hardware,
        ] {
            assert_eq!(likely_cause_from_proto(likely_cause_to_proto(cause)), cause);
        }
    }

    #[test]
    fn alert_status_round_trips_every_variant() {
        for status in [
            alerts::AlertStatus::Active,
            alerts::AlertStatus::Acked { by: "a".into() },
            alerts::AlertStatus::Dismissed { by: "b".into() },
            alerts::AlertStatus::Cleared,
        ] {
            assert_eq!(
                alert_status_from_proto(&alert_status_to_proto(&status)),
                Some(status)
            );
        }
    }

    #[test]
    fn alert_event_round_trips_through_proto_and_back() {
        let event = alerts::AlertEvent {
            id: 3,
            kind: alerts::AlertKind::Fd,
            channel: 5,
            at: 1_000,
            value: 72.0,
            replay_range: 500..1_500,
            likely_cause: alerts::LikelyCause::Hardware,
            status: alerts::AlertStatus::Acked { by: "Cole".into() },
        };
        let wire = alert_event_to_proto(&event);
        assert_eq!(alert_event_from_proto(&wire), Some(event));
    }

    /// TODO M5.10: `mic_check` now round-trips both directions (it used to
    /// be dropped here, back when `mictrace-core` had nowhere to put it).
    #[test]
    fn channel_entry_from_proto_carries_mic_check() {
        let snapshot =
            proto::ChannelSnapshot::new(7, "Lav 7".to_string(), proto::CheckState::Attention);
        let entry = channel_entry_from_proto(&snapshot);
        assert_eq!(entry.id, 7);
        assert_eq!(entry.name, "Lav 7");
        assert_eq!(entry.mic_check, mic_check::CheckState::Attention);
    }

    #[test]
    fn fault_class_round_trips_every_variant() {
        for class in marked_events::FaultClass::ALL {
            let wire = fault_class_to_proto(class);
            assert_eq!(fault_class_from_proto(wire), Some(class));
        }
    }

    #[test]
    fn marked_event_flattens_feature_slice_to_a_plain_vec() {
        let mut links = HashMap::new();
        links.insert(3u16, 7u32);
        let sample = marked_events::FeatureSample {
            at: 48_000,
            rms_db: -20.0,
            peak_db: -9.0,
            fd_score: 72.0,
            moisture: true,
            click_rate: 1.5,
            hf_ratio: 0.2,
            dropout: false,
            dc_offset: 0.0,
            mute_stuck: false,
            lf_thump: 0.0,
            click_low: 0.0,
            rattle: 0.0,
            env_ceiling: false,
        };
        let event = marked_events::MarkedEvent::create(
            9,
            3,
            48_000..96_000,
            Some(marked_events::FaultClass::Moisture),
            marked_events::FeatureSlice::new(vec![sample]),
            "tech2".into(),
            60_000,
            &links,
        );
        let wire = marked_event_to_proto(&event);
        assert_eq!(wire.id, 9);
        assert_eq!(wire.channel, 3);
        assert_eq!(wire.mic, Some(7));
        assert_eq!(wire.range, proto::TimeRange::new(48_000, 96_000));
        assert_eq!(wire.class, Some(proto::FaultClass::Moisture));
        assert_eq!(wire.author, "tech2");
        assert_eq!(wire.features.len(), 1);
        assert_eq!(wire.features[0].fd_score, 72.0);
        assert!(wire.features[0].moisture);
    }

    #[test]
    fn channel_snapshot_defaults_mic_check_to_unchecked() {
        let entry = sample_channel(4, "Lav 12");
        let wire = channel_snapshot(&entry, None);
        assert_eq!(wire.id, 4);
        assert_eq!(wire.name, "Lav 12");
        assert_eq!(wire.mic_check, proto::CheckState::Unchecked);
    }

    #[test]
    fn channel_snapshot_reflects_the_entrys_real_mic_check_state() {
        let mut entry = sample_channel(4, "Lav 12");
        entry.mic_check = mic_check::CheckState::Checked {
            by: "Cole".into(),
            at: 480_000,
        };
        let wire = channel_snapshot(&entry, None);
        assert_eq!(
            wire.mic_check,
            proto::CheckState::Checked {
                by: "Cole".into(),
                at: 480_000
            }
        );
    }

    #[test]
    fn mic_check_state_to_and_from_proto_round_trips_every_variant() {
        for state in [
            mic_check::CheckState::Unchecked,
            mic_check::CheckState::Checked {
                by: "Cole".into(),
                at: 480_000,
            },
            mic_check::CheckState::Attention,
        ] {
            let wire = mic_check_state_to_proto(&state);
            assert_eq!(mic_check_state_from_proto(&wire), state);
        }
    }

    /// No configured telemetry sources/bindings — the vast majority of this
    /// module's tests don't care about them, so this pair of empty defaults
    /// is threaded through as the last two `build_state_snapshot` args
    /// wherever that's true; the dedicated telemetry tests below construct
    /// real ones instead.
    fn no_telemetry() -> (
        Vec<telemetry_cfg::TelemetrySourceConfig>,
        telemetry_cfg::BindingTable,
    ) {
        (Vec::new(), telemetry_cfg::BindingTable::default())
    }

    #[test]
    fn group_converts_every_field_and_round_trips() {
        let group = groups::Group {
            id: 3,
            name: "Ensemble".into(),
            color: groups::GroupColor::opaque(10, 20, 30),
            members: vec![1, 2, 3],
        };
        let wire = group_to_proto(&group);
        assert_eq!(wire.id, 3);
        assert_eq!(wire.name, "Ensemble");
        assert_eq!(wire.color, proto::GroupColor::new(10, 20, 30, 255));
        assert_eq!(wire.members, vec![1, 2, 3]);
        assert_eq!(group_from_proto(&wire), group);
    }

    #[test]
    fn build_state_snapshot_sorts_groups_by_id() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let groups = vec![
            groups::Group {
                id: 2,
                name: "B".into(),
                color: groups::GroupColor::default(),
                members: vec![],
            },
            groups::Group {
                id: 1,
                name: "A".into(),
                color: groups::GroupColor::default(),
                members: vec![],
            },
        ];
        let snapshot = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &groups,
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let ids: Vec<u32> = snapshot.groups.iter().map(|g| g.id).collect();
        assert_eq!(ids, vec![1, 2]);
    }

    /// Locks in the spec/03 "hash must cover them so reconnect divergence is
    /// caught" requirement for M5.9's groups, same shape as
    /// `state_hash_changes_when_a_binding_changes`'s identical M5.4 lock-in.
    #[test]
    fn state_hash_changes_when_a_group_changes() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let no_groups: Vec<groups::Group> = Vec::new();
        let with_group = vec![groups::Group {
            id: 0,
            name: "Act 1".into(),
            color: groups::GroupColor::opaque(200, 0, 0),
            members: vec![1],
        }];
        let snap_a = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &no_groups,
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let snap_b = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &with_group,
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_ne!(state_hash(&snap_a), state_hash(&snap_b));
    }

    /// Locks in the spec/03 "hash must cover them so reconnect divergence is
    /// caught" requirement for M5.11's notebook entries, same shape as
    /// `state_hash_changes_when_a_group_changes`'s identical M5.9 lock-in.
    #[test]
    fn state_hash_changes_when_a_notebook_entry_is_added() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let mut notebook = crate::notebook::Notebook::default();
        let empty = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            notebook.entries(),
            &crate::actor::ActorLibrary::default(),
        );
        notebook.add_auto(
            0,
            crate::notebook::AUTO_AUTHOR,
            "Mic check complete 1/1",
            Vec::new(),
            crate::notebook::NoteTarget::Show,
            None,
        );
        let with_entry = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            notebook.entries(),
            &crate::actor::ActorLibrary::default(),
        );
        assert_ne!(state_hash(&empty), state_hash(&with_entry));
    }

    /// Same lock-in as the notebook test above, for a channel's bound
    /// actor (spec/04 §4.1, TODO M5.11/X.31) — binding one with every other
    /// field held constant must still flip the hash. Post-X.31 the binding
    /// is a library link, so this drives it the way the app now does.
    #[test]
    fn state_hash_changes_when_a_channels_actor_changes() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let mut library = crate::actor::ActorLibrary::default();
        let id = library.add(crate::actor::ActorProfile::new("Anna", "Lead"));
        let mut with_actor = sample_channel(1, "Lav 12");
        with_actor.actor_link = Some(id);
        let snap_a = build_state_snapshot(
            &[sample_channel(1, "Lav 12")],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &library,
        );
        let snap_b = build_state_snapshot(
            &[with_actor],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &library,
        );
        assert_ne!(state_hash(&snap_a), state_hash(&snap_b));
    }

    /// The X.31 load-bearing case: the library is project-only and never
    /// rides the wire, so a *library-side* profile edit (renaming an actor
    /// every channel link stays pointed at) has to reach clients purely by
    /// changing what `channel_snapshot` resolves to. If it didn't move the
    /// hash, a reconnecting client would keep rendering the stale name.
    #[test]
    fn state_hash_changes_when_a_linked_actors_profile_is_edited() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let mut library = crate::actor::ActorLibrary::default();
        let id = library.add(crate::actor::ActorProfile::new("Anna", "Lead"));
        let mut channel = sample_channel(1, "Lav 12");
        channel.actor_link = Some(id);
        let channels = [channel];

        let before = build_state_snapshot(
            &channels,
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &library,
        );
        library
            .get_mut(id)
            .expect("the actor just added")
            .profile
            .name = "Anna Reyes".into();
        let after = build_state_snapshot(
            &channels,
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &library,
        );

        assert_ne!(state_hash(&before), state_hash(&after));
        assert_eq!(after.channels[0].actor.as_ref().unwrap().name, "Anna Reyes");
    }

    #[test]
    fn build_state_snapshot_sorts_notebook_entries_by_id() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let mut notebook = crate::notebook::Notebook::default();
        notebook.add_manual(
            0,
            "Cole",
            "first",
            crate::notebook::NoteTarget::Show,
            vec![],
        );
        notebook.add_manual(
            0,
            "Cole",
            "second",
            crate::notebook::NoteTarget::Show,
            vec![],
        );
        // Reversed input order -- the canonical output must still be sorted
        // by id, same "shuffled input, byte-identical output" guarantee
        // every other list `build_state_snapshot` assembles gets.
        let mut entries = notebook.entries().to_vec();
        entries.reverse();
        let snapshot = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &entries,
            &crate::actor::ActorLibrary::default(),
        );
        let ids: Vec<u64> = snapshot.notebook_entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![0, 1]);
    }

    #[test]
    fn actor_profile_round_trips_through_proto_and_back() {
        let actor = crate::actor::ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: Some("she/her".into()),
            notes: vec![1, 2],
        };
        let wire = actor_profile_to_proto(&actor);
        assert_eq!(wire.name, "Anna");
        assert_eq!(wire.role, "Lead");
        assert_eq!(wire.photo, Some("actors/anna.jpg".to_string()));
        assert_eq!(wire.pronouns, Some("she/her".to_string()));
        let back = actor_profile_from_proto(&wire);
        // `notes` doesn't ride the wire (this fn's own doc comment) -- every
        // other field must survive the round trip exactly.
        assert_eq!(back.name, actor.name);
        assert_eq!(back.role, actor.role);
        assert_eq!(back.photo, actor.photo);
        assert_eq!(back.pronouns, actor.pronouns);
        assert!(back.notes.is_empty());
    }

    /// A channel's actor reaches the wire as the profile its `actor_link`
    /// resolves to in the library (TODO X.31) — the client never sees the
    /// link itself, so the *rendered* identity is what must survive.
    #[test]
    fn channel_snapshot_carries_the_linked_actors_profile() {
        let mut library = crate::actor::ActorLibrary::default();
        let id = library.add(crate::actor::ActorProfile::new("Anna", "Lead"));
        let mut entry = sample_channel(4, "Lav 12");
        entry.actor_link = Some(id);

        let wire = channel_snapshot(&entry, library.profile_for(entry.actor_link));
        assert_eq!(wire.actor.as_ref().unwrap().name, "Anna");
        assert_eq!(wire.actor.as_ref().unwrap().role, "Lead");
    }

    /// `spare` rides the wire only alongside an actor — a flag on an
    /// unlinked channel is meaningless (spec/04 §4.1).
    #[test]
    fn channel_snapshot_carries_spare_only_with_an_actor() {
        let mut library = crate::actor::ActorLibrary::default();
        let id = library.add(crate::actor::ActorProfile::new("Anna", "Lead"));
        let mut entry = sample_channel(4, "Lav 12");
        entry.spare = true;

        assert!(!channel_snapshot(&entry, None).spare);

        entry.actor_link = Some(id);
        assert!(channel_snapshot(&entry, library.profile_for(entry.actor_link)).spare);
    }

    /// The inverse conversion drops `actor_link` deliberately — a client
    /// holds no library to resolve one against (`channel_entry_from_proto`'s
    /// own doc comment). The identity itself is still on the snapshot,
    /// which is what every client-mode surface actually renders from.
    #[test]
    fn channel_entry_from_proto_leaves_actor_link_unset_but_keeps_the_snapshots_profile() {
        let mut library = crate::actor::ActorLibrary::default();
        let id = library.add(crate::actor::ActorProfile::new("Anna", "Lead"));
        let mut entry = sample_channel(4, "Lav 12");
        entry.actor_link = Some(id);

        let wire = channel_snapshot(&entry, library.profile_for(entry.actor_link));
        let back = channel_entry_from_proto(&wire);
        assert_eq!(back.actor_link, None);
        assert_eq!(wire.actor.as_ref().unwrap().name, "Anna");
    }

    /// A channel whose link points at a since-removed actor renders as "no
    /// actor" rather than panicking (`ActorLibrary::profile_for`'s own doc
    /// comment) — a dangling link must never take the wire path down.
    #[test]
    fn a_dangling_actor_link_sends_no_actor_rather_than_panicking() {
        let library = crate::actor::ActorLibrary::default();
        let mut entry = sample_channel(4, "Lav 12");
        entry.actor_link = Some(99);

        let wire = channel_snapshot(&entry, library.profile_for(entry.actor_link));
        assert_eq!(wire.actor, None);
    }

    #[test]
    fn notebook_entry_round_trips_through_proto_and_back() {
        let mut notebook = crate::notebook::Notebook::default();
        notebook.add_manual(
            480_000,
            "Cole",
            "buzzing on cue 12",
            crate::notebook::NoteTarget::Channel(4),
            vec!["rf".into()],
        );
        let entry = &notebook.entries()[0];
        let wire = notebook_entry_to_proto(entry);
        assert_eq!(wire.text, "buzzing on cue 12");
        assert_eq!(wire.target, proto::NoteTarget::Channel(4));
        let back = notebook_entry_from_proto(&wire).expect("decodes");
        assert_eq!(&back, entry);
    }

    #[test]
    fn build_state_snapshot_sorts_shuffled_channels_by_id() {
        let channels = vec![
            sample_channel(3, "C"),
            sample_channel(1, "A"),
            sample_channel(2, "B"),
        ];
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let snapshot = build_state_snapshot(
            &channels,
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let ids: Vec<u16> = snapshot.channels.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[test]
    fn build_state_snapshot_sorts_patch_entries_by_device_input() {
        let mut patch = patch::Patch::new();
        patch.set(5, 0);
        patch.set(1, 1);
        patch.set(3, 2);
        let (sources, bindings) = no_telemetry();
        let snapshot = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let inputs: Vec<u16> = snapshot.patch.iter().map(|e| e.device_input).collect();
        assert_eq!(inputs, vec![1, 3, 5]);
    }

    #[test]
    fn build_state_snapshot_sorts_alerts_and_marked_events_by_id() {
        let patch = patch::Patch::new();
        let a = alerts::AlertEvent {
            id: 5,
            kind: alerts::AlertKind::Peak,
            channel: 0,
            at: 0,
            value: 0.0,
            replay_range: 0..1,
            likely_cause: alerts::LikelyCause::Unknown,
            status: alerts::AlertStatus::Active,
        };
        let mut b = a.clone();
        b.id = 1;
        let (sources, bindings) = no_telemetry();
        let snapshot = build_state_snapshot(
            &[],
            &patch,
            [&a, &b].into_iter(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let ids: Vec<u64> = snapshot.alerts.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![1, 5]);

        let m1 = marked_events::MarkedEvent::create(
            9,
            0,
            0..1,
            None,
            marked_events::FeatureSlice::default(),
            "t".into(),
            0,
            &HashMap::new(),
        );
        let m2 = marked_events::MarkedEvent::create(
            2,
            0,
            0..1,
            None,
            marked_events::FeatureSlice::default(),
            "t".into(),
            0,
            &HashMap::new(),
        );
        let snapshot = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[m1, m2],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let ids: Vec<u64> = snapshot.marked_events.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![2, 9]);
    }

    #[test]
    fn build_state_snapshot_sorts_telemetry_sources_by_id_and_bindings_by_channel() {
        let patch = patch::Patch::new();
        let sources = vec![
            telemetry_cfg::TelemetrySourceConfig {
                source_id: "shure-slp:10.0.0.5:2202".into(),
                label: "Rack A".into(),
                kind: telemetry_cfg::TelemetrySourceKind::MockDemo { channels: 4 },
            },
            telemetry_cfg::TelemetrySourceConfig {
                source_id: "mock:demo".into(),
                label: "Demo".into(),
                kind: telemetry_cfg::TelemetrySourceKind::MockDemo { channels: 2 },
            },
        ];
        let mut bindings = telemetry_cfg::BindingTable::new();
        bindings.set(5, "mock:demo", 0);
        bindings.set(1, "mock:demo", 1);
        let snapshot = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let source_ids: Vec<&str> = snapshot
            .telemetry_sources
            .iter()
            .map(|e| e.source_id.as_str())
            .collect();
        assert_eq!(source_ids, vec!["mock:demo", "shure-slp:10.0.0.5:2202"]);
        let channels: Vec<u16> = snapshot.bindings.iter().map(|e| e.channel).collect();
        assert_eq!(channels, vec![1, 5]);
    }

    #[test]
    fn equal_states_from_differently_ordered_input_encode_and_hash_identically() {
        let a_channels = vec![sample_channel(1, "A"), sample_channel(2, "B")];
        let b_channels = vec![sample_channel(2, "B"), sample_channel(1, "A")];
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let snap_a = build_state_snapshot(
            &a_channels,
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let snap_b = build_state_snapshot(
            &b_channels,
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_eq!(
            postcard::to_allocvec(&snap_a).unwrap(),
            postcard::to_allocvec(&snap_b).unwrap(),
            "canonical ordering must make shuffled-input snapshots byte-identical"
        );
        assert_eq!(state_hash(&snap_a), state_hash(&snap_b));
    }

    #[test]
    fn state_hash_is_deterministic() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let snapshot = build_state_snapshot(
            &[sample_channel(1, "A")],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_eq!(state_hash(&snapshot), state_hash(&snapshot));
    }

    #[test]
    fn state_hash_changes_when_a_channel_name_changes() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let a = build_state_snapshot(
            &[sample_channel(1, "A")],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let b = build_state_snapshot(
            &[sample_channel(1, "A-renamed")],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_ne!(state_hash(&a), state_hash(&b));
    }

    /// Locks in the spec/03 "hash must cover them" requirement for M5.10's
    /// per-channel mic-check state — a mic-check change with every other
    /// field held constant must still flip the hash, exactly like a channel
    /// rename above.
    #[test]
    fn state_hash_changes_when_a_mic_check_state_changes() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let mut checked = sample_channel(1, "A");
        checked.mic_check = mic_check::CheckState::Checked {
            by: "Cole".into(),
            at: 480_000,
        };
        let a = build_state_snapshot(
            &[sample_channel(1, "A")],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let b = build_state_snapshot(
            &[checked],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_ne!(state_hash(&a), state_hash(&b));
    }

    #[test]
    fn state_hash_changes_when_an_alert_status_changes() {
        let patch = patch::Patch::new();
        let active = alerts::AlertEvent {
            id: 1,
            kind: alerts::AlertKind::Peak,
            channel: 1,
            at: 0,
            value: 0.0,
            replay_range: 0..1,
            likely_cause: alerts::LikelyCause::Unknown,
            status: alerts::AlertStatus::Active,
        };
        let mut acked = active.clone();
        acked.status = alerts::AlertStatus::Acked { by: "x".into() };
        let (sources, bindings) = no_telemetry();
        let snap_active = build_state_snapshot(
            &[],
            &patch,
            std::iter::once(&active),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let snap_acked = build_state_snapshot(
            &[],
            &patch,
            std::iter::once(&acked),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_ne!(state_hash(&snap_active), state_hash(&snap_acked));
    }

    /// Locks in the spec/03 "hash must cover them so reconnect divergence is
    /// caught" requirement for the M5.4 binding table specifically — a
    /// binding change with every other field held constant must still flip
    /// the hash, exactly like a channel rename ([`state_hash_changes_when_a_
    /// channel_name_changes`]) or an alert status change already do above.
    #[test]
    fn state_hash_changes_when_a_binding_changes() {
        let patch = patch::Patch::new();
        let sources = vec![telemetry_cfg::TelemetrySourceConfig {
            source_id: "mock:demo".into(),
            label: "Demo".into(),
            kind: telemetry_cfg::TelemetrySourceKind::MockDemo { channels: 2 },
        }];
        let mut unbound = telemetry_cfg::BindingTable::new();
        let mut bound = telemetry_cfg::BindingTable::new();
        bound.set(1, "mock:demo", 0);

        let snap_unbound = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &unbound,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        let snap_bound = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bound,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_ne!(state_hash(&snap_unbound), state_hash(&snap_bound));

        // A no-op mutation (unbinding an already-unbound channel) must
        // *not* perturb the hash -- confirms the sensitivity above is
        // tracking real content, not incidental churn.
        unbound.unbind(99);
        let snap_unbound_again = build_state_snapshot(
            &[],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &unbound,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_eq!(state_hash(&snap_unbound), state_hash(&snap_unbound_again));
    }

    /// Golden value for a fixed tiny snapshot — changing [`state_hash`]'s
    /// truncation/byte-order is a wire-visible break (this module's doc
    /// comment); a diff here means that happened, deliberately or not. This
    /// value was recomputed for M5.9 (adding `StateSnapshot::groups`) and
    /// again for M5.11: adding `ChannelSnapshot::actor` and
    /// `StateSnapshot::notebook_entries` changed every snapshot's postcard
    /// encoding (two new, always-present fields), same kind of deliberate
    /// wire-shape change M5.4's/M5.9's own recomputation notes already
    /// cover. Recomputed once more for spec/04 rev. 2026-10-07's
    /// `ChannelSnapshot::spare` (a third always-present field on every
    /// channel, same deliberate wire-shape change).
    #[test]
    fn state_hash_golden_value_for_a_fixed_tiny_snapshot() {
        let patch = patch::Patch::new();
        let (sources, bindings) = no_telemetry();
        let snapshot = build_state_snapshot(
            &[sample_channel(1, "Host")],
            &patch,
            std::iter::empty(),
            &[],
            &sources,
            &bindings,
            &[],
            &[],
            &crate::actor::ActorLibrary::default(),
        );
        assert_eq!(state_hash(&snapshot), 0xb01b509ab9d6c7bd_u64);
    }
}
