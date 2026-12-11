//! Shared wire types (spec/03-network-protocol.md §3.3).
//!
//! `mictrace-proto` is a leaf crate (AGENTS.md's dependency direction:
//! `proto ← core`, never the reverse) so it cannot import
//! `mictrace_engine`/`mictrace_core` types directly — every type below is
//! this crate's own, wire-friendly mirror of a domain type that lives in
//! one of those crates. Each doc comment names exactly what it mirrors and
//! any deliberate scope cut versus the live entity; wiring these back to
//! the real types (`From`/`TryFrom` conversions) is M4.5's job, not this
//! one's.
//!
//! A few of the entities spec/04 describes (`Notebook`, the full `Channel`)
//! don't exist in `mictrace-core` yet — `mictrace_core::marked_events`
//! already established the convention of a plain integer-id placeholder
//! type for these (`NotebookEntryId`); the same placeholder is repeated
//! here so the wire shape doesn't have to change twice once it lands.
//! `Group`/`MicAsset` used to be in this same boat (`GroupId`/`MicAssetId`
//! placeholders) but both now have real `mictrace-core` entities
//! (`mictrace_core::groups`/`mictrace_core::mic_inventory`) — their wire id
//! aliases below just mirror those real types now.
//!
//! ## `#[non_exhaustive]`
//! Every public enum here is `#[non_exhaustive]` (spec/03 §3.3's own
//! literal instruction). For structs it's applied selectively: types that
//! mirror an entity likely to grow new fields as the corresponding
//! `mictrace-core`/`mictrace-engine` model fills in ([`AlertEvent`],
//! [`ChannelPatch`], [`ChannelSnapshot`], [`StateSnapshot`],
//! [`MarkedEvent`], [`MeterBatch`], [`TimelineBatch`], [`LtcFrame`]) carry
//! it, each with a `new()` constructor since `#[non_exhaustive]` blocks
//! external struct-literal construction; small, already-finished
//! coordinate-like records that mirror a stable, already-frozen engine
//! struct ([`TimeRange`], [`crate::framing::DatagramHeader`],
//! [`PatchEntry`], [`MeterFrame`], [`TimelineChannelPoint`],
//! [`LtcTimecode`], [`FeatureSample`] — see its own doc comment) don't,
//! since plain construction ergonomics matter more than forward-compat for
//! those and a real shape change there is a `PROTO_VER` bump either way.
//! [`WaveformBatch`] (TODO M4.12) joins the `#[non_exhaustive]` group with
//! [`MeterBatch`]/[`TimelineBatch`] — same "another datagram batch struct
//! likely to grow" reasoning.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;

/// `mictrace_core::patch::ChannelId`.
pub type ChannelId = u16;

/// `mictrace_core::alerts::SampleTime` — samples since engine start, the
/// universal timestamp (spec/03 §3.5).
pub type SampleTime = u64;

/// `mictrace_core::alerts::AlertEvent::id`.
pub type AlertId = u64;

/// Placeholder for `mictrace_core::marked_events::MicAssetId` (spec/04
/// §4.7's `MicAsset` entity lands M5.7).
pub type MicAssetId = u32;

/// Placeholder for `mictrace_core::marked_events::NotebookEntryId` (spec/04
/// §4.1's `Notebook` lands M5.11).
pub type NotebookEntryId = u64;

/// `mictrace_core::marked_events::MarkedEventId`.
pub type MarkedEventId = u64;

/// `mictrace_core::groups::SnapshotId` — spec/04 §4.4's group-scoped
/// `Snapshot` id.
pub type SnapshotId = u32;

/// `mictrace_core::groups::GroupId` — spec/04 §4.1's `Group` id.
pub type GroupId = u32;

/// Placeholder id for spec/04 §4.1's `ActorProfile`, referenced by
/// [`NoteTarget::Actor`]. `ActorProfile` doesn't exist as a `mictrace-core`
/// entity yet (lands alongside the full `Channel`, M5.x).
pub type ActorId = u32;

/// Absolute sample-time span (start, exclusive end), the wire form of
/// `std::ops::Range<SampleTime>` (`mictrace_core::marked_events::SampleRange`,
/// `AlertEvent::replay_range`). A dedicated struct rather than `Range`
/// itself: postcard/serde can encode `Range` fine, but a fixed two-field
/// struct is a stable, explicit wire shape that doesn't ride on serde's own
/// (unrelated-to-us) choices for a std type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    pub start: SampleTime,
    pub end: SampleTime,
}

impl TimeRange {
    pub fn new(start: SampleTime, end: SampleTime) -> Self {
        Self { start, end }
    }
}

impl From<Range<SampleTime>> for TimeRange {
    fn from(r: Range<SampleTime>) -> Self {
        Self {
            start: r.start,
            end: r.end,
        }
    }
}

impl From<TimeRange> for Range<SampleTime> {
    fn from(t: TimeRange) -> Self {
        t.start..t.end
    }
}

/// A display name a client identifies itself/its operator by. Placeholder
/// for spec/04's `ClientName` — that type doesn't exist anywhere in the
/// codebase yet (`mictrace_core::alerts::AlertStatus::Acked::by` and
/// `mictrace_core::marked_events::MarkedEvent::author` both use plain
/// `String` today with a doc comment noting `ClientName` "is introduced
/// with M4's network/proto layer"). This *is* that introduction; wiring
/// `mictrace-core`'s `String` fields to this alias is M4.5.
pub type ClientName = String;

/// spec/03 §3.3's `Command::Hello { ..., kind }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ClientKind {
    Desktop,
    Ios,
}

/// spec/04 §4.2's mic-check lifecycle: `Unchecked -> Checked { by, at }`,
/// plus `Attention` ("checked but has an issue"). `mictrace-core` tracks
/// this for real as of TODO M5.10 (`mictrace_core::mic_check::CheckState`,
/// converted at the wire boundary by `mictrace_core::wire::
/// mic_check_state_to_proto`/`_from_proto`) — this type's shape was stable
/// from the moment it was introduced, so that landing needed no wire change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CheckState {
    Unchecked,
    Checked { by: ClientName, at: SampleTime },
    Attention,
}

/// spec/03 §3.6's `mark`/`edit` permission bits, as named by
/// `Event::Denied` (TODO M4.9) when a client's `Command` was refused
/// server-side for lacking one of them. Deliberately has **no** `Listen`
/// variant: `listen` is granted unconditionally to every paired client
/// (spec/03 §3.6 "listen (always)") and can never be revoked or denied —
/// `mictrace_server::net::pairing::Permissions::listen` always returns
/// `true` by construction, see that method's own doc comment — so there is
/// nothing a `Listen` variant here could ever mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum DeniedPermission {
    Mark,
    Edit,
}

/// spec/04 §4.1's Notebook entry `target: Channel | Actor | Show` — mirrors
/// `mictrace_core::notebook::NoteTarget` (landed M5.11) variant-for-variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NoteTarget {
    Channel(ChannelId),
    Actor(ActorId),
    Show,
}

/// `mictrace_core::marked_events::FaultClass` — spec/08 §8.1's 14-row
/// taxonomy, table order, mirrored variant-for-variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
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

/// `mictrace_core::alerts::AlertKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AlertKind {
    Peak,
    Fd,
    Silence,
    Battery,
    LowRf,
    /// Receiver-reported RF interference (PROTO_VER 5).
    Interference,
}

/// `mictrace_core::alerts::LikelyCause`. "No telemetry bound -> `Unknown`"
/// is spec's own v1 default (`mictrace_core::alerts` doc comment), mirrored
/// here as `#[default]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LikelyCause {
    #[default]
    Unknown,
    RfLink,
    Hardware,
}

/// `mictrace_core::alerts::AlertStatus` — spec/04 §4.3's
/// `Active -> Acked { by } | Dismissed { by } -> Cleared` lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AlertStatus {
    Active,
    Acked { by: ClientName },
    Dismissed { by: ClientName },
    Cleared,
}

/// `mictrace_core::alerts::AlertEvent`, field-for-field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AlertEvent {
    pub id: AlertId,
    pub kind: AlertKind,
    pub channel: ChannelId,
    pub at: SampleTime,
    /// The metric that crossed the threshold: peak dBFS for `Peak`, RMS
    /// dBFS for `Silence`, the 0..=100 FD score for `Fd`.
    pub value: f32,
    pub replay_range: TimeRange,
    pub likely_cause: LikelyCause,
    pub status: AlertStatus,
}

impl AlertEvent {
    /// `#[non_exhaustive]` blocks struct-literal construction from outside
    /// this crate (new fields may be added without a breaking change), so
    /// downstream construction (M4.5's `mictrace-core` glue, and this
    /// crate's own integration tests) goes through this constructor.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: AlertId,
        kind: AlertKind,
        channel: ChannelId,
        at: SampleTime,
        value: f32,
        replay_range: TimeRange,
        likely_cause: LikelyCause,
        status: AlertStatus,
    ) -> Self {
        Self {
            id,
            kind,
            channel,
            at,
            value,
            replay_range,
            likely_cause,
            status,
        }
    }
}

/// `mictrace_engine::mixbus::ListenSelection`. Engine channel indices are
/// `u32` (an internal implementation choice, kept general); the wire form
/// follows `mictrace-core`'s client-facing [`ChannelId`] (`u16`) instead,
/// matching every other wire type here — 128 channels always fits, so the
/// narrowing is lossless in practice. `Multi`'s trim map is a `Vec` of
/// pairs rather than the engine's `HashMap`: `HashMap` iteration order is
/// unspecified, which would make wire bytes (and golden-byte tests)
/// non-deterministic for no benefit here.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ListenSelection {
    #[default]
    None,
    Solo(ChannelId),
    Multi(Vec<(ChannelId, f32)>),
}

impl ListenSelection {
    pub fn solo(channel: ChannelId) -> Self {
        Self::Solo(channel)
    }

    pub fn multi(trims: impl IntoIterator<Item = (ChannelId, f32)>) -> Self {
        Self::Multi(trims.into_iter().collect())
    }
}

/// `mictrace_engine::transport::TransportCommand` (spec/03 §3.2 "Per-client
/// replay transport", TODO M4.14) — mirrors the engine type variant-for-
/// variant, the same engine-mirroring convention [`ListenSelection`]'s own
/// doc comment establishes. Every variant's payload is already a plain
/// `u64` absolute sample time on the engine-start clock shared with
/// meters/timeline/alerts (`mictrace_engine::transport`'s module doc
/// comment), so there is nothing to narrow here the way `ListenSelection`'s
/// channel ids need to be — this wire type carries the engine enum's fields
/// unchanged. Wire<->engine conversion lives server/desktop-side (mirroring
/// `to_engine_selection`/`from_engine_selection`, `mictrace-server::
/// audio_stream`'s doc comment), never in this leaf crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TransportCommand {
    /// Snap back to the live tap.
    Live,
    /// Seek to an absolute sample time (clamped to the live edge
    /// server/client-side, same as the engine type).
    Seek(u64),
    /// Step the cursor back `n` samples.
    JumpBack(u64),
    /// Step the cursor forward `n` samples.
    JumpForward(u64),
    /// Toggle play/pause.
    TogglePlay,
}

/// `mictrace_core::patch::PatchEntry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchEntry {
    pub device_input: u16,
    pub channel: ChannelId,
}

/// One channel's actor/performer binding (spec/04 §4.1's `ActorProfile`,
/// TODO M5.11) — the wire mirror of `mictrace_core::actor::ActorProfile`.
/// `photo` is a project-directory-relative path (spec/04 §4.6) — metadata
/// only, meaningless to a client that has no copy of the server's project
/// directory. The headshot's **bytes** don't ride the snapshot either: a
/// client resolves [`photo_id`](Self::photo_id) into pixels on demand via
/// `Command::RequestActorPhoto` and the `UniStreamHeader::ActorPhoto` uni
/// stream the server answers with (spec/03 §3.2 "Actor photo transfer").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ActorProfileEntry {
    pub name: String,
    pub role: String,
    pub pronouns: Option<String>,
    pub photo: Option<String>,
    /// Opaque version id of the photo `photo` names: equal ids mean "the
    /// same image", a changed id means "fetch it again". Clients key their
    /// photo cache on it and never interpret it. `None` when there is no
    /// photo (or the server couldn't stat the file). Ignored on inbound
    /// `EditChannel` — the server always recomputes it from the file it
    /// actually holds. Set via [`Self::with_photo_id`].
    pub photo_id: Option<u64>,
}

impl ActorProfileEntry {
    pub fn new(
        name: String,
        role: String,
        pronouns: Option<String>,
        photo: Option<String>,
    ) -> Self {
        Self {
            name,
            role,
            pronouns,
            photo,
            photo_id: None,
        }
    }

    pub fn with_photo_id(mut self, photo_id: Option<u64>) -> Self {
        self.photo_id = photo_id;
        self
    }
}

/// `Command::EditChannel`'s payload. `mictrace_core::project::ChannelEntry`
/// only has `{ id, name, actor }` today — the full `Channel` entity
/// (receiver_link, mic_link, alert_overrides, color; spec/04 §4.1) lands
/// with later M5.x tasks. (`ltc_source` left this list at X.49: spec/04
/// rev. 2026-07-30 moved LTC designation to the project's device-input
/// level, server-hardware-bound like the patch, so it is deliberately not
/// wire-editable.) `name`/`actor` are edit-able over the wire; every field
/// here is `Option` so new ones can be added without a breaking change once
/// the entity grows.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChannelPatch {
    pub name: Option<String>,
    /// spec/05 §5.2's card context menu "Edit actor…" (name/role/headshot),
    /// TODO M5.11. The edit dialog always submits the complete profile, so
    /// this is a whole-value replace, not a per-field patch:
    /// `Some(None)` clears the channel's actor entirely; `Some(Some(_))`
    /// replaces it wholesale; `None` (the default, matching `name` above)
    /// leaves it untouched. Set via [`Self::with_actor`] rather than a
    /// constructor argument so `ChannelPatch::new(name)`'s many existing
    /// call sites (a plain rename, `actor` untouched) don't all need
    /// updating for a field only the new actor-edit path uses.
    pub actor: Option<Option<ActorProfileEntry>>,
}

impl ChannelPatch {
    pub fn new(name: Option<String>) -> Self {
        Self { name, actor: None }
    }

    pub fn with_actor(mut self, actor: Option<ActorProfileEntry>) -> Self {
        self.actor = Some(actor);
        self
    }
}

/// One channel's client-visible state inside a [`StateSnapshot`]/
/// [`crate::delta::DeltaPayload::ChannelUpdated`] — the wire mirror of
/// `mictrace_core::project::ChannelEntry` plus a mic-check placeholder (see
/// [`CheckState`]'s doc comment).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChannelSnapshot {
    pub id: ChannelId,
    pub name: String,
    pub mic_check: CheckState,
    /// spec/04 §4.1's `actor: ActorProfile?` (TODO M5.11). Carried so a
    /// client's card grid can render the actor name/role/initials. The
    /// headshot's bytes are **not** inlined (spec/04 §4.6: "actor photos
    /// live beside [the project file]", a server-local filesystem
    /// concern): the entry carries `ActorProfileEntry::photo_id` and the
    /// client fetches the image on demand. Until it arrives the card shows
    /// the initials placeholder. Set via [`Self::with_actor`] so
    /// `ChannelSnapshot::new`'s many existing call sites don't need
    /// updating.
    pub actor: Option<ActorProfileEntry>,
    /// spec/04 §4.1's `spare`: this channel is `actor`'s backup pack. A
    /// label only (the card shows a SPARE badge); meaningless when `actor`
    /// is `None`. Set via [`Self::with_spare`], like `actor`.
    pub spare: bool,
}

impl ChannelSnapshot {
    pub fn new(id: ChannelId, name: String, mic_check: CheckState) -> Self {
        Self {
            id,
            name,
            mic_check,
            actor: None,
            spare: false,
        }
    }

    pub fn with_spare(mut self, spare: bool) -> Self {
        self.spare = spare;
        self
    }

    pub fn with_actor(mut self, actor: Option<ActorProfileEntry>) -> Self {
        self.actor = actor;
        self
    }
}

/// One 1 Hz sample of `mictrace_core::marked_events::FeatureSample`,
/// field-for-field. Not `#[non_exhaustive]`: unlike this crate's other wire
/// structs, this one mirrors an already-stable `mictrace-core` type that
/// itself isn't `#[non_exhaustive]`, and its 13-field shape is exactly
/// spec/08 §8.2's fixed feature vector — a `new()` taking 13 positional
/// arguments would be worse ergonomics than plain struct-literal
/// construction (available to every crate, not just this one, precisely
/// because it isn't marked non-exhaustive).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FeatureSample {
    pub at: SampleTime,
    pub rms_db: f32,
    pub peak_db: f32,
    pub fd_score: f32,
    pub moisture: bool,
    pub click_rate: f32,
    pub hf_ratio: f32,
    pub dropout: bool,
    pub dc_offset: f32,
    pub mute_stuck: bool,
    pub lf_thump: f32,
    pub click_low: f32,
    pub rattle: f32,
    pub env_ceiling: bool,
}

/// `mictrace_core::marked_events::MarkedEvent`. `features` flattens
/// `FeatureSlice { samples: Vec<FeatureSample> }` to a plain
/// `Vec<FeatureSample>` — that wrapper struct exists in `mictrace-core` only
/// to give the series a named type for `impl`s (`FromIterator`, etc.); on
/// the wire it carries no information a bare `Vec` doesn't.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MarkedEvent {
    pub id: MarkedEventId,
    pub channel: ChannelId,
    pub mic: Option<MicAssetId>,
    pub range: TimeRange,
    pub class: Option<FaultClass>,
    pub features: Vec<FeatureSample>,
    pub author: ClientName,
    pub at: SampleTime,
    pub note: Option<NotebookEntryId>,
}

impl MarkedEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: MarkedEventId,
        channel: ChannelId,
        mic: Option<MicAssetId>,
        range: TimeRange,
        class: Option<FaultClass>,
        features: Vec<FeatureSample>,
        author: ClientName,
        at: SampleTime,
        note: Option<NotebookEntryId>,
    ) -> Self {
        Self {
            id,
            channel,
            mic,
            range,
            class,
            features,
            author,
            at,
            note,
        }
    }
}

/// One channel's reading inside a [`MeterBatch`] datagram —
/// `mictrace_engine::meters::MeterFrame`, with `channel` narrowed from the
/// engine's `u32` index to the wire's [`ChannelId`] (see
/// [`ListenSelection`]'s doc comment for why that's lossless here).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MeterFrame {
    pub channel: ChannelId,
    pub rms_db: f32,
    pub peak_db: f32,
    pub clip: bool,
}

/// spec/03 §3.2's 30 Hz meters datagram payload. Sits after a
/// [`crate::framing::DatagramHeader`] on the wire (the header, not this
/// struct, carries the timestamp/sequence — see `framing`'s module doc).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MeterBatch {
    pub frames: Vec<MeterFrame>,
}

impl MeterBatch {
    pub fn new(frames: Vec<MeterFrame>) -> Self {
        Self { frames }
    }

    /// TODO M4.7's datagram payload encoding: the **bare** batch struct,
    /// postcard-encoded directly — not wrapped in `Event::Meters(...)`. The
    /// `DatagramHeader.kind` byte already discriminates which struct
    /// follows a given datagram (spec/03 §3.2's "Wire details" block), so
    /// wrapping this in `Event`'s own enum tag on a path sent ~30 times a
    /// second per client would just add bytes to say something the header
    /// already said. Mirrors `Command`/`Event::encode`/`decode`'s shape so
    /// callers (`net::broadcast`, `net::client_audio`) don't need their own
    /// `postcard` dependency for this.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// One channel's 1 Hz point inside a [`TimelineBatch`] —
/// `mictrace_engine::decimate::TimelinePoint`'s three fields plus the
/// channel id the engine's per-channel decimator instance doesn't need to
/// carry itself.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TimelineChannelPoint {
    pub channel: ChannelId,
    pub rms_db: f32,
    pub peak_db: f32,
    pub fd_score: f32,
}

/// spec/03 §3.2's 1 Hz timeline datagram payload: every channel's point for
/// one absolute 1 Hz index
/// (`mictrace_engine::decimate::ChannelDecimator`'s `points_end`-style
/// absolute indexing, spec/02 §2.7).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TimelineBatch {
    pub index: u64,
    pub points: Vec<TimelineChannelPoint>,
}

impl TimelineBatch {
    pub fn new(index: u64, points: Vec<TimelineChannelPoint>) -> Self {
        Self { index, points }
    }

    /// See [`MeterBatch::encode`]'s doc comment — identical bare-struct
    /// datagram-payload convention, kept consistent between the two kinds.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// Quantizes one waveform min/max sample (engine `f32`, bounded `-1..1`) to
/// the wire's `i8` form (spec/03 §3.2 "Waveform streaming"): `round(clamp(x,
/// -1, 1) * 127)`. At card size the resulting `±1/127` error is invisible,
/// and it cuts wire cost 4× vs. sending raw `f32` pairs. The clamp means an
/// out-of-range input (shouldn't happen — the engine's min/max are already
/// bounded — but a defensive clamp costs nothing) never overflows `i8`:
/// `127.0.round() as i8 == 127` and `(-127.0).round() as i8 == -127`, both
/// well inside `i8`'s `-128..=127` range.
pub fn quantize_waveform_sample(x: f32) -> i8 {
    (x.clamp(-1.0, 1.0) * 127.0).round() as i8
}

/// Inverse of [`quantize_waveform_sample`]: `q / 127.0`.
pub fn dequantize_waveform_sample(q: i8) -> f32 {
    f32::from(q) / 127.0
}

/// spec/03 §3.2's `WAVEFORM` datagram payload (TODO M4.12): quantized
/// signed min/max columns for every channel over one absolute column-index
/// range. Sits after a [`crate::framing::DatagramHeader`] on the wire (same
/// bare-struct convention as [`MeterBatch`]/[`TimelineBatch`] — see
/// [`MeterBatch::encode`]'s doc comment — the header carries the
/// timestamp/sequence, this struct just the data). `first_column` is the
/// engine decimator's absolute column index (spec/02 §2.7, the same
/// indexing `mictrace_server::engine_thread::LatestWaveforms` uses);
/// receivers place columns by index, never by arrival order. `data` is
/// channel-major and dense: channel 0's `cols` `(min, max)` pairs, then
/// channel 1's, … for `channels` dense ids `0..channels` (no per-channel id
/// is spent on the wire) — `data.len() == channels as usize * cols as
/// usize * 2`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WaveformBatch {
    pub first_column: u64,
    pub channels: u16,
    pub cols: u8,
    pub data: Vec<i8>,
}

impl WaveformBatch {
    pub fn new(first_column: u64, channels: u16, cols: u8, data: Vec<i8>) -> Self {
        Self {
            first_column,
            channels,
            cols,
            data,
        }
    }

    /// See [`MeterBatch::encode`]'s doc comment — identical bare-struct
    /// datagram-payload convention, kept consistent across all three
    /// datagram kinds.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// One channel's 1 Hz history point inside a [`HistoryBackfillBody`] —
/// [`TimelineChannelPoint`]'s three data fields without the redundant
/// `channel` id: [`ChannelHistory`] already carries it once for the whole
/// per-channel series, the same "no per-column id, dense/channel-major"
/// economy [`WaveformBatch`]'s own doc comment establishes for waveform
/// columns.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TimelineHistoryPoint {
    pub rms_db: f32,
    pub peak_db: f32,
    pub fd_score: f32,
}

/// One channel's retained history inside a [`HistoryBackfillBody`] (spec/03
/// §3.2 "Replay bulk transfer + history backfill", TODO M4.15): its
/// currently-retained quantized waveform columns and 1 Hz timeline points,
/// each with the absolute index its first entry starts at — the same
/// indexing [`WaveformBatch::first_column`]/[`TimelineBatch::index`] use,
/// so a client places this history by index exactly like it places live
/// datagram data, letting the two merge (live wins on collision — spec/03
/// §3.2) rather than needing a separate code path.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChannelHistory {
    pub channel: ChannelId,
    /// Absolute index of `waveform`'s first `(min, max)` pair — same
    /// quantization as [`WaveformBatch::data`] (`quantize_waveform_sample`),
    /// `waveform.len() == cols * 2`.
    pub waveform_first_column: u64,
    pub waveform: Vec<i8>,
    /// Absolute index of `timeline`'s first point.
    pub timeline_first_index: u64,
    pub timeline: Vec<TimelineHistoryPoint>,
}

impl ChannelHistory {
    pub fn new(
        channel: ChannelId,
        waveform_first_column: u64,
        waveform: Vec<i8>,
        timeline_first_index: u64,
        timeline: Vec<TimelineHistoryPoint>,
    ) -> Self {
        Self {
            channel,
            waveform_first_column,
            waveform,
            timeline_first_index,
            timeline,
        }
    }
}

/// [`crate::framing::UniStreamHeader::HistoryBackfill`]'s payload (spec/03
/// §3.2, TODO M4.15): every channel's retained history, sent once right
/// after `Welcome`/`Event::ReplayConfig` so a late-joining client's
/// cards/Timeline show the full retained window immediately instead of
/// starting flat and filling over real time (retiring TODO M4.12's
/// "starts flat" note). Same bare-struct wire convention as
/// [`MeterBatch`]/[`TimelineBatch`]/[`WaveformBatch`] — see
/// [`MeterBatch::encode`]'s doc comment — even though this one rides a uni
/// stream rather than a datagram: `UniStreamHeader` already carries the
/// framing/kind discrimination a datagram's `DatagramHeader` would, so
/// there's nothing an `Event` wrapper would add here either.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HistoryBackfillBody {
    pub channels: Vec<ChannelHistory>,
}

impl HistoryBackfillBody {
    pub fn new(channels: Vec<ChannelHistory>) -> Self {
        Self { channels }
    }

    /// See [`MeterBatch::encode`]'s doc comment — identical bare-struct
    /// payload convention.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

/// `mictrace_engine::ltc::LtcTimecode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LtcTimecode {
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
    pub frames: u8,
}

/// `mictrace_engine::ltc::Fps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Fps {
    Fps24,
    Fps25,
    /// 30000/1001 fps, drop-frame numbering.
    Fps2997Df,
    Fps30,
}

/// `mictrace_engine::ltc::LtcFrame`, field-for-field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LtcFrame {
    pub hms_f: LtcTimecode,
    pub fps: Fps,
    pub drop_frame: bool,
    pub locked: bool,
    pub user_bits: u32,
    pub age_frames: u32,
}

impl LtcFrame {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hms_f: LtcTimecode,
        fps: Fps,
        drop_frame: bool,
        locked: bool,
        user_bits: u32,
        age_frames: u32,
    ) -> Self {
        Self {
            hms_f,
            fps,
            drop_frame,
            locked,
            user_bits,
            age_frames,
        }
    }
}

/// One receiver channel's periodic telemetry reading (spec/04 §4.5,
/// `mictrace_telemetry::TelemetrySample`'s wire mirror, TODO M5.4) — one per
/// receiver channel per poll tick; [`crate::Event::Telemetry`]'s payload is
/// a `Vec` of these. `channel` is the server-resolved binding against the
/// live [`ReceiverBindingEntry`] table — `None` for an unbound receiver
/// channel, still sent so the binding UI's live probe can show every
/// discovered receiver channel, bound or not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TelemetryUpdate {
    pub source_id: String,
    pub rx_channel: u16,
    pub channel: Option<ChannelId>,
    /// Battery level, percent (0-100), normalized across protocols.
    pub battery: Option<u8>,
    /// RF antenna A signal strength, dBm.
    pub rf_a_dbm: Option<i16>,
    /// RF antenna B signal strength, dBm.
    pub rf_b_dbm: Option<i16>,
    /// Audio/RF quality, normalized to 0-5 across protocols.
    pub quality: Option<u8>,
    /// Which diversity antennas the receiver currently has selected, for
    /// families that report it. `None` means "not reported"; `Some` with
    /// both flags false means "reported, neither active" (no transmitter).
    ///
    /// Landed at PROTO_VER 2 (TODO X.47). Postcard is not self-describing,
    /// so this field shifts every element of
    /// [`crate::Event::Telemetry`]'s `Vec` — a v1 peer would misparse from
    /// the second element on. That is the whole reason for the bump.
    pub antennas: Option<Antennas>,
    pub carrier: bool,
    /// The receiver's own interference flag (Shure `RF_INT_DET`/
    /// `INTERFERENCE_STATUS`). `None` means "not reported by this family",
    /// not "clear". Landed at PROTO_VER 5 — same postcard story as
    /// `antennas` above.
    pub interference: Option<bool>,
}

impl TelemetryUpdate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source_id: String,
        rx_channel: u16,
        channel: Option<ChannelId>,
        battery: Option<u8>,
        rf_a_dbm: Option<i16>,
        rf_b_dbm: Option<i16>,
        quality: Option<u8>,
        carrier: bool,
    ) -> Self {
        Self {
            source_id,
            rx_channel,
            channel,
            battery,
            rf_a_dbm,
            rf_b_dbm,
            quality,
            antennas: None,
            carrier,
            interference: None,
        }
    }

    /// Attach the diversity-antenna pair (builder-style).
    ///
    /// Deliberately not another parameter on [`TelemetryUpdate::new`], which
    /// already carries `#[allow(clippy::too_many_arguments)]` at eight — a
    /// ninth positional `Option` next to `quality`'s `Option<u8>` is a
    /// transposition waiting to happen, and every existing call site would
    /// have had to change to say "no antennas".
    pub fn with_antennas(mut self, antennas: Option<Antennas>) -> Self {
        self.antennas = antennas;
        self
    }

    /// Attach the receiver's interference flag (builder-style, same reason
    /// as [`Self::with_antennas`]).
    pub fn with_interference(mut self, interference: Option<bool>) -> Self {
        self.interference = interference;
        self
    }
}

/// Which diversity antennas a receiver has selected for one channel —
/// wire twin of `mictrace_telemetry::Antennas`, mirrored by shape rather
/// than by import (this crate depends on nothing of ours).
///
/// A and B only; see that type's doc comment for why quadversity's C/D are
/// not carried and why that doesn't affect `carrier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Antennas {
    pub a: bool,
    pub b: bool,
}

/// One binding-table row inside a [`StateSnapshot`]/
/// [`crate::delta::DeltaPayload::TelemetryConfigChanged`] — which logical
/// channel a receiver channel feeds (spec/04 §4.5's binding UI, TODO M5.4).
/// Mirrors [`PatchEntry`]'s own "small, stable, no `#[non_exhaustive]`"
/// shape: plain construction ergonomics matter more than forward-compat
/// here, and a real shape change is a `PROTO_VER` bump either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverBindingEntry {
    pub channel: ChannelId,
    pub source_id: String,
    pub rx_channel: u16,
}

/// Which Shure receiver family a [`TelemetrySourceKind::ShureSlp`] source
/// talks to — mirrors `mictrace_telemetry::shure_slp::SlpFamily`
/// variant-for-variant. Spelled out here rather than imported:
/// `mictrace-telemetry` is a heavier, GPL-licensed crate this dependency-
/// light, dual-licensed leaf crate must never depend on (AGENTS.md's
/// dependency direction, `telemetry ← server` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ShureSlpFamily {
    /// ULX-D / QLX-D.
    UlxQlx,
    /// Axient Digital.
    Ad,
    /// SLX-D.
    Slx,
}

/// Which Sennheiser SSC address tree a [`TelemetrySourceKind::SennheiserSsc`]
/// source talks to — mirrors `mictrace_telemetry::sennheiser_ssc::SscFamily`
/// variant-for-variant, same "can't import that crate" rationale as
/// [`ShureSlpFamily`]'s own doc comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SennheiserSscFamily {
    /// EW-DX (e.g. EW-DX EM 2).
    EwDx,
    /// Digital 6000 (e.g. EM 6000).
    Digital6000,
}

/// A configured telemetry source's protocol + connection details (spec/04
/// §4.5/§4.6, spec/05 §5.9's binding UI "add/edit receiver sources (type,
/// IP)", TODO M5.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TelemetrySourceKind {
    /// The deterministic dev/demo source (`mictrace_telemetry::mock`).
    MockDemo { channels: u16 },
    ShureSlp {
        host: String,
        port: u16,
        family: ShureSlpFamily,
        channels: u16,
    },
    SennheiserSsc {
        host: String,
        port: u16,
        family: SennheiserSscFamily,
        channels: u16,
    },
}

/// One configured telemetry source inside a [`StateSnapshot`]/
/// [`crate::delta::DeltaPayload::TelemetryConfigChanged`] — the wire mirror
/// of `mictrace_core::telemetry_cfg::TelemetrySourceConfig` (TODO M5.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TelemetrySourceEntry {
    pub source_id: String,
    pub label: String,
    pub kind: TelemetrySourceKind,
}

impl TelemetrySourceEntry {
    pub fn new(source_id: String, label: String, kind: TelemetrySourceKind) -> Self {
        Self {
            source_id,
            label,
            kind,
        }
    }
}

/// `mictrace_core::groups::GroupColor` — spec/04 §4.1's group `color
/// (RGBA)`, field-for-field. Not `#[non_exhaustive]`: a plain, already-
/// stable RGBA quad, same "small coordinate-like record" precedent as
/// [`TimeRange`]/[`MeterFrame`] (this module's own top-of-file doc comment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl GroupColor {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

/// One group inside a [`StateSnapshot`]/
/// [`crate::delta::DeltaPayload::GroupsChanged`] — the wire mirror of
/// `mictrace_core::groups::Group` (spec/04 §4.1, TODO M5.9): name, color,
/// and its ordered member channel ids (spec/05 §5.2's "Drag to reorder
/// within a group" reorders exactly this `members` sequence).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GroupEntry {
    pub id: GroupId,
    pub name: String,
    pub color: GroupColor,
    pub members: Vec<ChannelId>,
}

impl GroupEntry {
    pub fn new(id: GroupId, name: String, color: GroupColor, members: Vec<ChannelId>) -> Self {
        Self {
            id,
            name,
            color,
            members,
        }
    }
}

/// One Notebook entry (spec/04 §4.1, spec/05 §5.7, TODO M5.11) — the wire
/// mirror of `mictrace_core::notebook::NotebookEntry`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NotebookEntry {
    pub id: NotebookEntryId,
    pub at: SampleTime,
    pub author: ClientName,
    pub text: String,
    pub tags: Vec<String>,
    pub auto: bool,
    pub target: NoteTarget,
    pub mic_asset: Option<MicAssetId>,
}

impl NotebookEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: NotebookEntryId,
        at: SampleTime,
        author: ClientName,
        text: String,
        tags: Vec<String>,
        auto: bool,
        target: NoteTarget,
        mic_asset: Option<MicAssetId>,
    ) -> Self {
        Self {
            id,
            at,
            author,
            text,
            tags,
            auto,
            target,
            mic_asset,
        }
    }
}

/// `Event::Welcome`'s payload — the v1 slice of spec/04's `Project` a
/// client can actually render today. Scoped to what exists in
/// `mictrace-core` right now (channels/patch entries, alerts, marked
/// events, telemetry config, groups, notebook entries); `Snapshot` and
/// `MicInventory` (spec/04 §4.1) aren't in this snapshot — `Snapshot` is a
/// deliberate scope cut (spec/04 §4.4's saved presets stay server-side/
/// project-only, `mictrace_core::project::Project::snapshots`'s own doc
/// comment covers why), and `MicInventory` isn't wire-synced yet (M5.7's own
/// scope cut) — each joins this struct non-breaking (it's
/// `#[non_exhaustive]`) when it does.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StateSnapshot {
    pub channels: Vec<ChannelSnapshot>,
    pub patch: Vec<PatchEntry>,
    /// Not-yet-`Cleared` alerts (`mictrace_core::alerts::AlertEngine::open_events`)
    /// — what the alerts panel shows (spec/05 §5.8); full history isn't
    /// snapshot state a fresh client needs to render.
    pub alerts: Vec<AlertEvent>,
    pub marked_events: Vec<MarkedEvent>,
    /// Every configured telemetry source (spec/04 §4.5/§4.6, TODO M5.4) —
    /// so a late-joining client's binding UI has the full source list
    /// without waiting for a `DeltaPayload::TelemetryConfigChanged`.
    pub telemetry_sources: Vec<TelemetrySourceEntry>,
    /// The whole receiver-binding table (spec/04 §4.5, TODO M5.4), same
    /// "ships in the snapshot too" reasoning as `telemetry_sources`.
    pub bindings: Vec<ReceiverBindingEntry>,
    /// Every group (spec/04 §4.1, TODO M5.9) — so a late-joining client's
    /// card grid renders group colors/membership immediately, same "ships
    /// in the snapshot too" reasoning as `telemetry_sources`/`bindings`.
    pub groups: Vec<GroupEntry>,
    /// Every Notebook entry (spec/04 §4.1, spec/05 §5.7, TODO M5.11) — so a
    /// late-joining client's Notebook window renders full history
    /// immediately, same "ships in the snapshot too" reasoning as
    /// `groups`/`telemetry_sources`. Set via [`Self::with_notebook_entries`]
    /// rather than a `new()` argument so that constructor's many existing
    /// call sites don't need updating for a field most of them don't
    /// exercise.
    pub notebook_entries: Vec<NotebookEntry>,
}

impl StateSnapshot {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        channels: Vec<ChannelSnapshot>,
        patch: Vec<PatchEntry>,
        alerts: Vec<AlertEvent>,
        marked_events: Vec<MarkedEvent>,
        telemetry_sources: Vec<TelemetrySourceEntry>,
        bindings: Vec<ReceiverBindingEntry>,
        groups: Vec<GroupEntry>,
    ) -> Self {
        Self {
            channels,
            patch,
            alerts,
            marked_events,
            telemetry_sources,
            bindings,
            groups,
            notebook_entries: Vec::new(),
        }
    }

    pub fn with_notebook_entries(mut self, notebook_entries: Vec<NotebookEntry>) -> Self {
        self.notebook_entries = notebook_entries;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: &T) -> T
    where
        T: Serialize + for<'de> Deserialize<'de>,
    {
        let bytes = postcard::to_allocvec(value).expect("encode");
        postcard::from_bytes(&bytes).expect("decode")
    }

    #[test]
    fn time_range_round_trips_and_converts_from_std_range() {
        let range: TimeRange = (10u64..20u64).into();
        assert_eq!(range, TimeRange::new(10, 20));
        assert_eq!(round_trip(&range), range);
        let std_range: Range<SampleTime> = range.into();
        assert_eq!(std_range, 10..20);
    }

    #[test]
    fn listen_selection_default_is_none() {
        assert_eq!(ListenSelection::default(), ListenSelection::None);
    }

    #[test]
    fn likely_cause_default_is_unknown() {
        assert_eq!(LikelyCause::default(), LikelyCause::Unknown);
    }

    #[test]
    fn meter_batch_encode_decode_round_trips_bare_not_event_wrapped() {
        let batch = MeterBatch::new(vec![MeterFrame {
            channel: 4,
            rms_db: -22.0,
            peak_db: -6.0,
            clip: true,
        }]);
        let bytes = batch.encode().expect("encode");
        // Bare-struct encoding (TODO M4.7's datagram payload decision): the
        // same bytes `postcard::to_allocvec` produces directly, with no
        // `Event` enum discriminant prepended.
        assert_eq!(
            bytes,
            postcard::to_allocvec(&batch).expect("postcard encode")
        );
        assert_eq!(MeterBatch::decode(&bytes).expect("decode"), batch);
    }

    #[test]
    fn timeline_batch_encode_decode_round_trips_bare_not_event_wrapped() {
        let batch = TimelineBatch::new(
            42,
            vec![TimelineChannelPoint {
                channel: 4,
                rms_db: -22.0,
                peak_db: -6.0,
                fd_score: 12.0,
            }],
        );
        let bytes = batch.encode().expect("encode");
        assert_eq!(
            bytes,
            postcard::to_allocvec(&batch).expect("postcard encode")
        );
        assert_eq!(TimelineBatch::decode(&bytes).expect("decode"), batch);
    }

    #[test]
    fn waveform_batch_encode_decode_round_trips_bare_not_event_wrapped() {
        let batch = WaveformBatch::new(1_000, 2, 2, vec![-127, 127, 0, 64, -10, 10, -1, 1]);
        let bytes = batch.encode().expect("encode");
        assert_eq!(
            bytes,
            postcard::to_allocvec(&batch).expect("postcard encode")
        );
        assert_eq!(WaveformBatch::decode(&bytes).expect("decode"), batch);
    }

    #[test]
    fn quantize_waveform_sample_maps_the_bounds_and_zero_exactly() {
        assert_eq!(quantize_waveform_sample(1.0), 127);
        assert_eq!(quantize_waveform_sample(-1.0), -127);
        assert_eq!(quantize_waveform_sample(0.0), 0);
    }

    #[test]
    fn quantize_waveform_sample_clamps_out_of_range_input() {
        assert_eq!(quantize_waveform_sample(5.0), 127);
        assert_eq!(quantize_waveform_sample(-5.0), -127);
        assert_eq!(quantize_waveform_sample(f32::INFINITY), 127);
        assert_eq!(quantize_waveform_sample(f32::NEG_INFINITY), -127);
    }

    #[test]
    fn dequantize_waveform_sample_is_the_inverse_of_quantize_at_the_bounds() {
        assert_eq!(dequantize_waveform_sample(127), 1.0);
        assert_eq!(dequantize_waveform_sample(-127), -1.0);
        assert_eq!(dequantize_waveform_sample(0), 0.0);
    }

    #[test]
    fn waveform_quantization_round_trip_error_is_bounded_by_one_step() {
        // 1/127 is the quantizer's step size -- the round-trip error for
        // any input in -1..=1 must never exceed half that step... but
        // `round()` already guarantees the encoded value is the *nearest*
        // step, so the bound this test locks in is a full step (1/127),
        // matching spec/03 §3.2's "at card size the ±1/127 error is
        // invisible" sizing claim.
        let samples = [-1.0, -0.7, -0.33, -0.001, 0.0, 0.001, 0.33, 0.7, 1.0];
        for &x in &samples {
            let q = quantize_waveform_sample(x);
            let back = dequantize_waveform_sample(q);
            let err = (back - x).abs();
            assert!(
                err <= 1.0 / 127.0 + f32::EPSILON,
                "round-trip error {err} for x={x} exceeds one quantization step"
            );
        }
    }

    #[test]
    fn history_backfill_body_encode_decode_round_trips_bare_not_event_wrapped() {
        let body = HistoryBackfillBody::new(vec![ChannelHistory::new(
            4,
            1_000,
            vec![-127, 127, 0, 64],
            998,
            vec![
                TimelineHistoryPoint {
                    rms_db: -20.0,
                    peak_db: -6.0,
                    fd_score: 12.0,
                },
                TimelineHistoryPoint {
                    rms_db: -18.0,
                    peak_db: -4.0,
                    fd_score: 15.0,
                },
            ],
        )]);
        let bytes = body.encode().expect("encode");
        assert_eq!(
            bytes,
            postcard::to_allocvec(&body).expect("postcard encode")
        );
        assert_eq!(HistoryBackfillBody::decode(&bytes).expect("decode"), body);
    }

    #[test]
    fn history_backfill_body_round_trips_with_multiple_channels_and_an_empty_one() {
        let body = HistoryBackfillBody::new(vec![
            ChannelHistory::new(0, 0, vec![], 0, vec![]),
            ChannelHistory::new(
                1,
                500,
                vec![10, -10],
                500,
                vec![TimelineHistoryPoint {
                    rms_db: -30.0,
                    peak_db: -10.0,
                    fd_score: 0.0,
                }],
            ),
        ]);
        assert_eq!(round_trip(&body), body);
    }

    #[test]
    fn state_snapshot_round_trips_with_nested_alert_and_marked_event() {
        let snapshot = StateSnapshot {
            channels: vec![ChannelSnapshot {
                id: 3,
                name: "Lav 12".into(),
                mic_check: CheckState::Checked {
                    by: "Cole".into(),
                    at: 480_000,
                },
                actor: Some(
                    ActorProfileEntry::new(
                        "Anna".into(),
                        "Lead".into(),
                        Some("she/her".into()),
                        Some("actors/anna.jpg".into()),
                    )
                    .with_photo_id(Some(u64::MAX)),
                ),
                spare: true,
            }],
            patch: vec![PatchEntry {
                device_input: 37,
                channel: 3,
            }],
            alerts: vec![AlertEvent {
                id: 1,
                kind: AlertKind::Fd,
                channel: 3,
                at: 480_000,
                value: 72.5,
                replay_range: TimeRange::new(430_000, 720_000),
                likely_cause: LikelyCause::Hardware,
                status: AlertStatus::Acked { by: "Dana".into() },
            }],
            marked_events: vec![MarkedEvent {
                id: 9,
                channel: 3,
                mic: Some(7),
                range: TimeRange::new(48_000, 96_000),
                class: Some(FaultClass::Moisture),
                features: vec![FeatureSample {
                    at: 48_000,
                    rms_db: -18.0,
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
                }],
                author: "tech2".into(),
                at: 60_000,
                note: Some(123),
            }],
            telemetry_sources: vec![TelemetrySourceEntry::new(
                "mock:demo".into(),
                "Demo receiver".into(),
                TelemetrySourceKind::MockDemo { channels: 4 },
            )],
            bindings: vec![ReceiverBindingEntry {
                channel: 3,
                source_id: "mock:demo".into(),
                rx_channel: 0,
            }],
            groups: vec![GroupEntry::new(
                0,
                "Act 1".into(),
                GroupColor::new(200, 0, 0, 255),
                vec![3],
            )],
            notebook_entries: vec![NotebookEntry::new(
                1,
                480_000,
                "Cole".into(),
                "buzzing on cue 12".into(),
                vec!["rf".into()],
                false,
                NoteTarget::Channel(3),
                Some(7),
            )],
        };
        assert_eq!(round_trip(&snapshot), snapshot);
    }

    #[test]
    fn group_entry_round_trips() {
        let entry = GroupEntry::new(
            2,
            "Ensemble".into(),
            GroupColor::new(10, 20, 30, 255),
            vec![1, 2, 3],
        );
        assert_eq!(round_trip(&entry), entry);
    }

    #[test]
    fn telemetry_update_round_trips_with_every_field_populated_and_all_none() {
        let full = TelemetryUpdate::new(
            "shure-slp:10.0.0.5:2202".into(),
            1,
            Some(4),
            Some(80),
            Some(-45),
            Some(-48),
            Some(5),
            true,
        )
        .with_antennas(Some(Antennas { a: true, b: false }))
        .with_interference(Some(true));
        assert_eq!(round_trip(&full), full);

        let unbound =
            TelemetryUpdate::new("mock:demo".into(), 0, None, None, None, None, None, false);
        assert_eq!(round_trip(&unbound), unbound);
    }

    #[test]
    fn receiver_binding_entry_round_trips() {
        let entry = ReceiverBindingEntry {
            channel: 7,
            source_id: "mock:demo".into(),
            rx_channel: 2,
        };
        assert_eq!(round_trip(&entry), entry);
    }

    #[test]
    fn telemetry_source_entry_round_trips_every_kind() {
        for kind in [
            TelemetrySourceKind::MockDemo { channels: 8 },
            TelemetrySourceKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::UlxQlx,
                channels: 4,
            },
            TelemetrySourceKind::SennheiserSsc {
                host: "10.0.0.6".into(),
                port: 45,
                family: SennheiserSscFamily::EwDx,
                channels: 2,
            },
        ] {
            let entry = TelemetrySourceEntry::new("src-1".into(), "Rack A".into(), kind);
            assert_eq!(round_trip(&entry), entry);
        }
    }
}
