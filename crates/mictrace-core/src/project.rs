//! Project file persistence (spec/01-architecture.md §Configuration &
//! persistence, spec/04-data-model.md §4.6): a relational SQLite database,
//! autosaved on a 2 s debounce with `.bak` rotation so a crash mid-write
//! never leaves a half-written file as the only copy.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mictrace_engine::ltc::Fps;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::actor::{ActorEntry, ActorLibrary, ActorProfile};
use crate::groups::{Group, GroupColor, MemberState, MicCheckResetPolicy, Snapshot};
use crate::marked_events::{FaultClass, FeatureSample, FeatureSlice, MarkedEvent};
use crate::mic_check::CheckState;
use crate::mic_inventory::{Date, MicAsset, MicAssetId, MicInventory, ShowFingerprint};
use crate::notebook::{NoteTarget, Notebook, NotebookEntry};
use crate::patch::{MonitorBus, OutputPatch, Patch};
use crate::telemetry_cfg::{
    BindingTable, SennheiserSscFamily, ShureSlpFamily, TelemetrySourceConfig, TelemetrySourceKind,
};

/// Full `Channel` entity (actor, receiver/mic links, alert overrides, ...)
/// lands with M3-M5; M1 only needs enough to patch and label a channel.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelEntry {
    pub id: u16,
    pub name: String,
    /// The physical mic asset patched to this channel tonight (spec/04
    /// §4.1/§4.7), or `None` if unlinked — an unlinked channel simply
    /// accrues no fingerprint (spec/04 §4.7). A mid-show mic swap (spec/04
    /// §4.7: "one-field edit") is exactly a plain assignment to this field
    /// — see `crate::mic_inventory::mic_swap_note_text` for the (not yet
    /// wired to a real Notebook) auto-note hook.
    pub mic_link: Option<MicAssetId>,
    /// spec/04 §4.1/§4.2's tri-state mic-check mark (spec/05 §5.6).
    pub mic_check: CheckState,
    /// spec/04 §4.1's `actor_link: ActorId?` — which
    /// `crate::actor::ActorLibrary` entry is bound to this channel (spec/05
    /// §5.11), resolved for display by `ActorLibrary::profile_for`.
    pub actor_link: Option<crate::actor::ActorId>,
    /// spec/04 §4.1's `spare`: this channel is `actor_link`'s backup pack
    /// rather than the one on stage. A label only — never changes metering,
    /// alerts or rendering strength. Meaningful only while `actor_link` is
    /// set; every path that clears the link clears this too.
    #[serde(default)]
    pub spare: bool,
}

/// Which raw device input carries SMPTE LTC timecode, if any (spec/02 §2.6,
/// spec/04 §4.2 rev. 2026-07-29). A *device input*, not a monitored channel:
/// timecode isn't a mic — designating it at the input level keeps it out of
/// the 128-channel grid entirely (no meters/FD/replay spent on it) and it
/// needs no patch entry. An input that *is* also patched to a channel still
/// decodes fine (the engine reads that channel's drained block instead of
/// the ring), it just costs the channel slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LtcConfig {
    /// 0-based device-input index on the capture device; `None` = no LTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_input: Option<u16>,
    /// Manual frame-rate override; `None` = auto-detect (the default —
    /// the decoder's rollover-based detection is authoritative for clean
    /// feeds, this exists for signals it might mis-lock on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_override: Option<Fps>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub patch: Patch,
    /// Where the stereo monitor mix lands on the output device (spec/05
    /// §5.9's Patch editor → Output tab).
    #[serde(default)]
    pub output_patch: OutputPatch,
    /// LTC source designation (spec/02 §2.6) — device-scoped like `patch`,
    /// so it lives in the project alongside it.
    #[serde(default)]
    pub ltc: LtcConfig,
    pub channels: Vec<ChannelEntry>,
    /// Manual fault labels (spec/04 §4.8).
    #[serde(default)]
    pub marked_events: Vec<MarkedEvent>,
    /// Configured wireless-receiver telemetry sources (spec/04 §4.5/§4.6).
    #[serde(default)]
    pub telemetry_sources: Vec<TelemetrySourceConfig>,
    /// The channel <-> receiver-channel binding table (spec/04 §4.5).
    #[serde(default)]
    pub bindings: BindingTable,
    /// Physical mic assets + health fingerprints (spec/04 §4.1/§4.7).
    #[serde(default)]
    pub mic_inventory: MicInventory,
    /// Groups (spec/04 §4.1); wire-synced to clients (`crate::wire::
    /// build_state_snapshot`) since group colors/membership affect what
    /// every connected card grid renders.
    #[serde(default)]
    pub groups: Vec<Group>,
    /// Per-group saved member state (spec/04 §4.4) — project-only: unlike
    /// `groups` itself, the saved presets aren't wire-synced (a recall's
    /// *effects* still broadcast through the ordinary per-field delta
    /// paths, `crate::groups::apply_snapshot`'s own doc comment).
    #[serde(default)]
    pub snapshots: Vec<Snapshot>,
    /// Entries: tagged to Show/Channel/Actor, auto vs. manual (spec/04
    /// §4.1, spec/05 §5.7); wire-synced to clients (`crate::wire::
    /// build_state_snapshot`) per spec/03 §3.3's `Command::AddNote`.
    #[serde(default)]
    pub notebook: Notebook,
    /// spec/04 §4.1's `ActorLibrary` — the show's cast, each person held
    /// once, pointed at by `ChannelEntry::actor_link`. Project-only, like
    /// `mic_inventory`/`snapshots`: clients receive each channel's
    /// *resolved* profile in its `ChannelSnapshot`
    /// (`crate::wire::channel_snapshot`), never the library itself.
    #[serde(default)]
    pub actor_library: ActorLibrary,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project.mictrace")
        .to_string();
    name.push_str(".bak");
    path.with_file_name(name)
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

/// Every table `Project` owns. `mictrace-desktop::show_file` layers its own
/// tables into the same file alongside these (mirroring the old JSON
/// wrapper's `#[serde(flatten)]` relationship, just at the SQL level) — see
/// that crate's `ensure_desktop_schema`.
///
/// Enums persist as `TEXT` holding the Rust variant name; booleans as
/// `INTEGER` 0/1. A `Vec<T>` field whose element order isn't otherwise
/// reconstructible (no natural sort, ids not guaranteed monotonic with
/// insertion) gets an explicit `position` column, since SQL rows carry no
/// inherent order of their own but these structs' `PartialEq` is order
/// sensitive.
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS patch_entries (
    position INTEGER PRIMARY KEY,
    device_input INTEGER NOT NULL,
    channel INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS output_patch_entries (
    device_output INTEGER PRIMARY KEY,
    bus TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS ltc_config (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    source_input INTEGER,
    fps_override TEXT
);

CREATE TABLE IF NOT EXISTS channels (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    name TEXT NOT NULL,
    mic_link INTEGER,
    mic_check_state TEXT NOT NULL,
    mic_check_by TEXT,
    mic_check_at INTEGER,
    actor_link INTEGER,
    spare INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS marked_events (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    channel INTEGER NOT NULL,
    mic INTEGER,
    range_start INTEGER NOT NULL,
    range_end INTEGER NOT NULL,
    class TEXT,
    author TEXT NOT NULL,
    at INTEGER NOT NULL,
    note INTEGER
);

CREATE TABLE IF NOT EXISTS marked_event_features (
    event_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    at INTEGER NOT NULL,
    rms_db REAL NOT NULL,
    peak_db REAL NOT NULL,
    fd_score REAL NOT NULL,
    moisture INTEGER NOT NULL,
    click_rate REAL NOT NULL,
    hf_ratio REAL NOT NULL,
    dropout INTEGER NOT NULL,
    dc_offset REAL NOT NULL,
    mute_stuck INTEGER NOT NULL,
    lf_thump REAL NOT NULL,
    click_low REAL NOT NULL,
    rattle REAL NOT NULL,
    env_ceiling INTEGER NOT NULL,
    PRIMARY KEY (event_id, seq)
);

CREATE TABLE IF NOT EXISTS telemetry_sources (
    source_id TEXT PRIMARY KEY,
    position INTEGER NOT NULL,
    label TEXT NOT NULL,
    kind TEXT NOT NULL,
    channels INTEGER NOT NULL,
    host TEXT,
    port INTEGER,
    family TEXT
);

CREATE TABLE IF NOT EXISTS bindings (
    channel INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    source_id TEXT NOT NULL,
    rx_channel INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS mic_assets (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    label TEXT NOT NULL,
    kind TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS mic_asset_notes (
    asset_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    note_id INTEGER NOT NULL,
    PRIMARY KEY (asset_id, position)
);

CREATE TABLE IF NOT EXISTS mic_fingerprints (
    asset_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    date INTEGER NOT NULL,
    spectral_tilt REAL NOT NULL,
    hf_ratio REAL NOT NULL,
    noise_floor_dbfs REAL NOT NULL,
    rel_sensitivity_db REAL NOT NULL,
    clicks_per_hour REAL NOT NULL,
    qualified_secs INTEGER NOT NULL,
    PRIMARY KEY (asset_id, seq)
);

CREATE TABLE IF NOT EXISTS groups (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    name TEXT NOT NULL,
    color_r INTEGER NOT NULL,
    color_g INTEGER NOT NULL,
    color_b INTEGER NOT NULL,
    color_a INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS group_members (
    group_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    channel INTEGER NOT NULL,
    PRIMARY KEY (group_id, position)
);

CREATE TABLE IF NOT EXISTS snapshots (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    group_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    color_r INTEGER NOT NULL,
    color_g INTEGER NOT NULL,
    color_b INTEGER NOT NULL,
    color_a INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS snapshot_members (
    snapshot_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    channel INTEGER NOT NULL,
    name TEXT NOT NULL,
    mic_check_reset_policy TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, position)
);

-- Row present = Some(AlertThresholds) for that member; absent = None.
CREATE TABLE IF NOT EXISTS snapshot_member_alert_overrides (
    snapshot_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    peak_dbfs REAL NOT NULL,
    fd_score INTEGER NOT NULL,
    silence_dbfs REAL NOT NULL,
    silence_hold_s INTEGER NOT NULL,
    battery_min INTEGER NOT NULL,
    rf_min_dbm INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, position)
);

-- No `next_id` counter table: `Notebook` has no remove method, so entries
-- are append-only and the counter is always one past the highest persisted
-- id (`Notebook::from_entries`).
CREATE TABLE IF NOT EXISTS notebook_entries (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    author TEXT NOT NULL,
    text TEXT NOT NULL,
    auto INTEGER NOT NULL,
    target_kind TEXT NOT NULL,
    target_channel INTEGER,
    target_actor INTEGER,
    mic_asset INTEGER
);

CREATE TABLE IF NOT EXISTS notebook_tags (
    entry_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY (entry_id, position)
);

CREATE TABLE IF NOT EXISTS actors (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    name TEXT NOT NULL,
    role TEXT NOT NULL,
    photo TEXT,
    pronouns TEXT
);

CREATE TABLE IF NOT EXISTS actor_notes (
    actor_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    note_id INTEGER NOT NULL,
    PRIMARY KEY (actor_id, position)
);
"#;

/// Creates every table `Project` owns if they don't already exist, and sets
/// the schema version. Idempotent — safe to call on every open.
/// `mictrace-desktop::show_file` calls this too before layering its own
/// tables into the same connection.
pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    // `channels.spare` (spec/04 rev. 2026-10-07) postdates the first
    // schema; `CREATE TABLE IF NOT EXISTS` won't add it to a file written
    // before, so add it in place.
    let has_spare = conn
        .prepare("SELECT 1 FROM pragma_table_info('channels') WHERE name = 'spare'")?
        .exists([])?;
    if !has_spare {
        conn.execute(
            "ALTER TABLE channels ADD COLUMN spare INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    conn.pragma_update(None, "user_version", 1i64)?;
    Ok(())
}

fn unknown_variant(context: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        format!("unrecognized {context}: {value:?}").into(),
    )
}

// --- Small enum <-> TEXT column mappings ------------------------------------

fn check_state_columns(state: &CheckState) -> (&'static str, Option<String>, Option<i64>) {
    match state {
        CheckState::Unchecked => ("Unchecked", None, None),
        CheckState::Checked { by, at } => ("Checked", Some(by.clone()), Some(*at as i64)),
        CheckState::Attention => ("Attention", None, None),
    }
}

fn check_state_from_columns(
    state: &str,
    by: Option<String>,
    at: Option<i64>,
) -> rusqlite::Result<CheckState> {
    Ok(match state {
        "Unchecked" => CheckState::Unchecked,
        "Checked" => CheckState::Checked {
            by: by.unwrap_or_default(),
            at: at.unwrap_or_default() as u64,
        },
        "Attention" => CheckState::Attention,
        other => return Err(unknown_variant("mic_check_state", other)),
    })
}

fn monitor_bus_text(bus: MonitorBus) -> &'static str {
    match bus {
        MonitorBus::Left => "Left",
        MonitorBus::Right => "Right",
    }
}

fn monitor_bus_from_text(s: &str) -> rusqlite::Result<MonitorBus> {
    Ok(match s {
        "Left" => MonitorBus::Left,
        "Right" => MonitorBus::Right,
        other => return Err(unknown_variant("bus", other)),
    })
}

fn fps_text(fps: Fps) -> &'static str {
    match fps {
        Fps::Fps24 => "Fps24",
        Fps::Fps25 => "Fps25",
        Fps::Fps2997Df => "Fps2997Df",
        Fps::Fps30 => "Fps30",
    }
}

fn fps_from_text(s: &str) -> rusqlite::Result<Fps> {
    Ok(match s {
        "Fps24" => Fps::Fps24,
        "Fps25" => Fps::Fps25,
        "Fps2997Df" => Fps::Fps2997Df,
        "Fps30" => Fps::Fps30,
        other => return Err(unknown_variant("fps_override", other)),
    })
}

fn reset_policy_text(policy: MicCheckResetPolicy) -> &'static str {
    match policy {
        MicCheckResetPolicy::Preserve => "Preserve",
        MicCheckResetPolicy::ResetToUnchecked => "ResetToUnchecked",
    }
}

fn reset_policy_from_text(s: &str) -> rusqlite::Result<MicCheckResetPolicy> {
    Ok(match s {
        "Preserve" => MicCheckResetPolicy::Preserve,
        "ResetToUnchecked" => MicCheckResetPolicy::ResetToUnchecked,
        other => return Err(unknown_variant("mic_check_reset_policy", other)),
    })
}

fn note_target_columns(target: &NoteTarget) -> (&'static str, Option<i64>, Option<i64>) {
    match target {
        NoteTarget::Show => ("Show", None, None),
        NoteTarget::Channel(c) => ("Channel", Some(*c as i64), None),
        NoteTarget::Actor(a) => ("Actor", None, Some(*a as i64)),
    }
}

fn note_target_from_columns(
    kind: &str,
    channel: Option<i64>,
    actor: Option<i64>,
) -> rusqlite::Result<NoteTarget> {
    Ok(match kind {
        "Show" => NoteTarget::Show,
        "Channel" => NoteTarget::Channel(channel.unwrap_or_default() as u16),
        "Actor" => NoteTarget::Actor(actor.unwrap_or_default() as u16),
        other => return Err(unknown_variant("target_kind", other)),
    })
}

fn shure_family_text(family: ShureSlpFamily) -> &'static str {
    match family {
        ShureSlpFamily::UlxQlx => "UlxQlx",
        ShureSlpFamily::Ad => "Ad",
        ShureSlpFamily::Slx => "Slx",
    }
}

fn shure_family_from_text(s: &str) -> rusqlite::Result<ShureSlpFamily> {
    Ok(match s {
        "UlxQlx" => ShureSlpFamily::UlxQlx,
        "Ad" => ShureSlpFamily::Ad,
        "Slx" => ShureSlpFamily::Slx,
        other => return Err(unknown_variant("shure family", other)),
    })
}

fn sennheiser_family_text(family: SennheiserSscFamily) -> &'static str {
    match family {
        SennheiserSscFamily::EwDx => "EwDx",
        SennheiserSscFamily::Digital6000 => "Digital6000",
    }
}

fn sennheiser_family_from_text(s: &str) -> rusqlite::Result<SennheiserSscFamily> {
    Ok(match s {
        "EwDx" => SennheiserSscFamily::EwDx,
        "Digital6000" => SennheiserSscFamily::Digital6000,
        other => return Err(unknown_variant("sennheiser family", other)),
    })
}

#[allow(clippy::type_complexity)]
fn telemetry_kind_columns(
    kind: &TelemetrySourceKind,
) -> (
    &'static str,
    i64,
    Option<String>,
    Option<i64>,
    Option<&'static str>,
) {
    match kind {
        TelemetrySourceKind::MockDemo { channels } => {
            ("MockDemo", *channels as i64, None, None, None)
        }
        TelemetrySourceKind::ShureSlp {
            host,
            port,
            family,
            channels,
        } => (
            "ShureSlp",
            *channels as i64,
            Some(host.clone()),
            Some(*port as i64),
            Some(shure_family_text(*family)),
        ),
        TelemetrySourceKind::SennheiserSsc {
            host,
            port,
            family,
            channels,
        } => (
            "SennheiserSsc",
            *channels as i64,
            Some(host.clone()),
            Some(*port as i64),
            Some(sennheiser_family_text(*family)),
        ),
    }
}

fn telemetry_kind_from_columns(
    kind: &str,
    channels: i64,
    host: Option<String>,
    port: Option<i64>,
    family: Option<String>,
) -> rusqlite::Result<TelemetrySourceKind> {
    Ok(match kind {
        "MockDemo" => TelemetrySourceKind::MockDemo {
            channels: channels as u16,
        },
        "ShureSlp" => TelemetrySourceKind::ShureSlp {
            host: host.unwrap_or_default(),
            port: port.unwrap_or_default() as u16,
            family: shure_family_from_text(family.as_deref().unwrap_or_default())?,
            channels: channels as u16,
        },
        "SennheiserSsc" => TelemetrySourceKind::SennheiserSsc {
            host: host.unwrap_or_default(),
            port: port.unwrap_or_default() as u16,
            family: sennheiser_family_from_text(family.as_deref().unwrap_or_default())?,
            channels: channels as u16,
        },
        other => return Err(unknown_variant("telemetry kind", other)),
    })
}

// --- Table read/write ------------------------------------------------------

fn write_patch(conn: &Connection, patch: &Patch) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM patch_entries", [])?;
    for (position, entry) in patch.entries().iter().enumerate() {
        conn.execute(
            "INSERT INTO patch_entries (position, device_input, channel) VALUES (?1, ?2, ?3)",
            params![
                position as i64,
                entry.device_input as i64,
                entry.channel as i64
            ],
        )?;
    }
    Ok(())
}

fn read_patch(conn: &Connection) -> rusqlite::Result<Patch> {
    let mut stmt =
        conn.prepare("SELECT device_input, channel FROM patch_entries ORDER BY position")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
    let mut patch = Patch::new();
    for row in rows {
        let (device_input, channel) = row?;
        patch.set(device_input as u16, channel as u16);
    }
    Ok(patch)
}

fn write_output_patch(conn: &Connection, output_patch: &OutputPatch) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM output_patch_entries", [])?;
    for entry in output_patch.entries() {
        conn.execute(
            "INSERT INTO output_patch_entries (device_output, bus) VALUES (?1, ?2)",
            params![entry.device_output as i64, monitor_bus_text(entry.bus)],
        )?;
    }
    Ok(())
}

fn read_output_patch(conn: &Connection) -> rusqlite::Result<OutputPatch> {
    let mut stmt =
        conn.prepare("SELECT device_output, bus FROM output_patch_entries ORDER BY device_output")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut output_patch = OutputPatch::new();
    for row in rows {
        let (device_output, bus) = row?;
        output_patch.set(device_output as u16, monitor_bus_from_text(&bus)?);
    }
    Ok(output_patch)
}

fn write_ltc(conn: &Connection, ltc: &LtcConfig) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO ltc_config (id, source_input, fps_override) VALUES (0, ?1, ?2)",
        params![
            ltc.source_input.map(|v| v as i64),
            ltc.fps_override.map(fps_text)
        ],
    )?;
    Ok(())
}

fn read_ltc(conn: &Connection) -> rusqlite::Result<LtcConfig> {
    conn.query_row(
        "SELECT source_input, fps_override FROM ltc_config WHERE id = 0",
        [],
        |row| {
            let source_input: Option<i64> = row.get(0)?;
            let fps_override: Option<String> = row.get(1)?;
            Ok((source_input, fps_override))
        },
    )
    .optional()?
    .map_or(Ok(LtcConfig::default()), |(source_input, fps_override)| {
        Ok(LtcConfig {
            source_input: source_input.map(|v| v as u16),
            fps_override: fps_override.as_deref().map(fps_from_text).transpose()?,
        })
    })
}

fn write_channels(conn: &Connection, channels: &[ChannelEntry]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM channels", [])?;
    for (position, channel) in channels.iter().enumerate() {
        let (state, by, at) = check_state_columns(&channel.mic_check);
        conn.execute(
            "INSERT INTO channels
                (id, position, name, mic_link, mic_check_state, mic_check_by, mic_check_at, actor_link, spare)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                channel.id as i64,
                position as i64,
                channel.name,
                channel.mic_link.map(|v| v as i64),
                state,
                by,
                at,
                channel.actor_link.map(|v| v as i64),
                channel.spare,
            ],
        )?;
    }
    Ok(())
}

fn read_channels(conn: &Connection) -> rusqlite::Result<Vec<ChannelEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, mic_link, mic_check_state, mic_check_by, mic_check_at, actor_link, spare
         FROM channels ORDER BY position",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ChannelEntry {
            id: row.get::<_, i64>(0)? as u16,
            name: row.get(1)?,
            mic_link: row.get::<_, Option<i64>>(2)?.map(|v| v as u32),
            mic_check: check_state_from_columns(
                &row.get::<_, String>(3)?,
                row.get(4)?,
                row.get(5)?,
            )?,
            actor_link: row.get::<_, Option<i64>>(6)?.map(|v| v as u32),
            spare: row.get::<_, bool>(7)?,
        })
    })?;
    rows.collect()
}

fn write_marked_events(conn: &Connection, events: &[MarkedEvent]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM marked_events", [])?;
    conn.execute("DELETE FROM marked_event_features", [])?;
    for (position, event) in events.iter().enumerate() {
        conn.execute(
            "INSERT INTO marked_events
                (id, position, channel, mic, range_start, range_end, class, author, at, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                event.id as i64,
                position as i64,
                event.channel as i64,
                event.mic.map(|v| v as i64),
                event.range.start as i64,
                event.range.end as i64,
                event.class.map(FaultClass::slug),
                event.author,
                event.at as i64,
                event.note.map(|v| v as i64),
            ],
        )?;
        for (seq, sample) in event.features.samples.iter().enumerate() {
            conn.execute(
                "INSERT INTO marked_event_features
                    (event_id, seq, at, rms_db, peak_db, fd_score, moisture, click_rate, hf_ratio,
                     dropout, dc_offset, mute_stuck, lf_thump, click_low, rattle, env_ceiling)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    event.id as i64,
                    seq as i64,
                    sample.at as i64,
                    sample.rms_db as f64,
                    sample.peak_db as f64,
                    sample.fd_score as f64,
                    sample.moisture,
                    sample.click_rate as f64,
                    sample.hf_ratio as f64,
                    sample.dropout,
                    sample.dc_offset as f64,
                    sample.mute_stuck,
                    sample.lf_thump as f64,
                    sample.click_low as f64,
                    sample.rattle as f64,
                    sample.env_ceiling,
                ],
            )?;
        }
    }
    Ok(())
}

fn read_marked_events(conn: &Connection) -> rusqlite::Result<Vec<MarkedEvent>> {
    let mut stmt = conn.prepare(
        "SELECT id, channel, mic, range_start, range_end, class, author, at, note
         FROM marked_events ORDER BY position",
    )?;
    let mut feature_stmt = conn.prepare(
        "SELECT at, rms_db, peak_db, fd_score, moisture, click_rate, hf_ratio, dropout,
                dc_offset, mute_stuck, lf_thump, click_low, rattle, env_ceiling
         FROM marked_event_features WHERE event_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, Option<i64>>(8)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (id, channel, mic, range_start, range_end, class, author, at, note) = row?;
        let class = class.as_deref().map(fault_class_from_text).transpose()?;
        let samples = feature_stmt
            .query_map(params![id], |row| {
                Ok(FeatureSample {
                    at: row.get::<_, i64>(0)? as u64,
                    rms_db: row.get::<_, f64>(1)? as f32,
                    peak_db: row.get::<_, f64>(2)? as f32,
                    fd_score: row.get::<_, f64>(3)? as f32,
                    moisture: row.get(4)?,
                    click_rate: row.get::<_, f64>(5)? as f32,
                    hf_ratio: row.get::<_, f64>(6)? as f32,
                    dropout: row.get(7)?,
                    dc_offset: row.get::<_, f64>(8)? as f32,
                    mute_stuck: row.get(9)?,
                    lf_thump: row.get::<_, f64>(10)? as f32,
                    click_low: row.get::<_, f64>(11)? as f32,
                    rattle: row.get::<_, f64>(12)? as f32,
                    env_ceiling: row.get(13)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        events.push(MarkedEvent {
            id: id as u64,
            channel: channel as u16,
            mic: mic.map(|v| v as u32),
            range: (range_start as u64)..(range_end as u64),
            class,
            features: FeatureSlice { samples },
            author,
            at: at as u64,
            note: note.map(|v| v as u64),
        });
    }
    Ok(events)
}

fn fault_class_from_text(s: &str) -> rusqlite::Result<FaultClass> {
    FaultClass::ALL
        .into_iter()
        .find(|class| class.slug() == s)
        .ok_or_else(|| unknown_variant("class", s))
}

fn write_telemetry_sources(
    conn: &Connection,
    sources: &[TelemetrySourceConfig],
) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM telemetry_sources", [])?;
    for (position, source) in sources.iter().enumerate() {
        let (kind, channels, host, port, family) = telemetry_kind_columns(&source.kind);
        conn.execute(
            "INSERT INTO telemetry_sources
                (source_id, position, label, kind, channels, host, port, family)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                source.source_id,
                position as i64,
                source.label,
                kind,
                channels,
                host,
                port,
                family
            ],
        )?;
    }
    Ok(())
}

fn read_telemetry_sources(conn: &Connection) -> rusqlite::Result<Vec<TelemetrySourceConfig>> {
    let mut stmt = conn.prepare(
        "SELECT source_id, label, kind, channels, host, port, family
         FROM telemetry_sources ORDER BY position",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut sources = Vec::new();
    for row in rows {
        let (source_id, label, kind, channels, host, port, family) = row?;
        sources.push(TelemetrySourceConfig {
            source_id,
            label,
            kind: telemetry_kind_from_columns(&kind, channels, host, port, family)?,
        });
    }
    Ok(sources)
}

fn write_bindings(conn: &Connection, bindings: &BindingTable) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM bindings", [])?;
    for (position, entry) in bindings.entries().iter().enumerate() {
        conn.execute(
            "INSERT INTO bindings (channel, position, source_id, rx_channel) VALUES (?1, ?2, ?3, ?4)",
            params![
                entry.channel as i64,
                position as i64,
                entry.source_id,
                entry.rx_channel as i64
            ],
        )?;
    }
    Ok(())
}

fn read_bindings(conn: &Connection) -> rusqlite::Result<BindingTable> {
    let mut stmt =
        conn.prepare("SELECT channel, source_id, rx_channel FROM bindings ORDER BY position")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut bindings = BindingTable::new();
    for row in rows {
        let (channel, source_id, rx_channel) = row?;
        bindings.set(channel as u16, source_id, rx_channel as u16);
    }
    Ok(bindings)
}

fn write_mic_inventory(conn: &Connection, inventory: &MicInventory) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM mic_assets", [])?;
    conn.execute("DELETE FROM mic_asset_notes", [])?;
    conn.execute("DELETE FROM mic_fingerprints", [])?;
    for (position, asset) in inventory.assets.iter().enumerate() {
        conn.execute(
            "INSERT INTO mic_assets (id, position, label, kind) VALUES (?1, ?2, ?3, ?4)",
            params![asset.id as i64, position as i64, asset.label, asset.kind],
        )?;
        for (note_position, note_id) in asset.notes.iter().enumerate() {
            conn.execute(
                "INSERT INTO mic_asset_notes (asset_id, position, note_id) VALUES (?1, ?2, ?3)",
                params![asset.id as i64, note_position as i64, *note_id as i64],
            )?;
        }
        for (seq, fp) in asset.fingerprint.iter().enumerate() {
            conn.execute(
                "INSERT INTO mic_fingerprints
                    (asset_id, seq, date, spectral_tilt, hf_ratio, noise_floor_dbfs,
                     rel_sensitivity_db, clicks_per_hour, qualified_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    asset.id as i64,
                    seq as i64,
                    fp.date.0 as i64,
                    fp.spectral_tilt as f64,
                    fp.hf_ratio as f64,
                    fp.noise_floor_dbfs as f64,
                    fp.rel_sensitivity_db as f64,
                    fp.clicks_per_hour as f64,
                    fp.qualified_secs as i64,
                ],
            )?;
        }
    }
    Ok(())
}

fn read_mic_inventory(conn: &Connection) -> rusqlite::Result<MicInventory> {
    let mut stmt = conn.prepare("SELECT id, label, kind FROM mic_assets ORDER BY position")?;
    let mut notes_stmt =
        conn.prepare("SELECT note_id FROM mic_asset_notes WHERE asset_id = ?1 ORDER BY position")?;
    let mut fp_stmt = conn.prepare(
        "SELECT date, spectral_tilt, hf_ratio, noise_floor_dbfs, rel_sensitivity_db,
                clicks_per_hour, qualified_secs
         FROM mic_fingerprints WHERE asset_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut assets = Vec::new();
    for row in rows {
        let (id, label, kind) = row?;
        let notes = notes_stmt
            .query_map(params![id], |row| Ok(row.get::<_, i64>(0)? as u64))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let fingerprint = fp_stmt
            .query_map(params![id], |row| {
                Ok(ShowFingerprint {
                    date: Date(row.get::<_, i64>(0)? as i32),
                    spectral_tilt: row.get::<_, f64>(1)? as f32,
                    hf_ratio: row.get::<_, f64>(2)? as f32,
                    noise_floor_dbfs: row.get::<_, f64>(3)? as f32,
                    rel_sensitivity_db: row.get::<_, f64>(4)? as f32,
                    clicks_per_hour: row.get::<_, f64>(5)? as f32,
                    qualified_secs: row.get::<_, i64>(6)? as u32,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assets.push(MicAsset {
            id: id as u32,
            label,
            kind,
            notes,
            fingerprint,
        });
    }
    Ok(MicInventory { assets })
}

fn write_groups(conn: &Connection, groups: &[Group]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM groups", [])?;
    conn.execute("DELETE FROM group_members", [])?;
    for (position, group) in groups.iter().enumerate() {
        conn.execute(
            "INSERT INTO groups (id, position, name, color_r, color_g, color_b, color_a)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                group.id as i64,
                position as i64,
                group.name,
                group.color.r as i64,
                group.color.g as i64,
                group.color.b as i64,
                group.color.a as i64,
            ],
        )?;
        for (member_position, channel) in group.members.iter().enumerate() {
            conn.execute(
                "INSERT INTO group_members (group_id, position, channel) VALUES (?1, ?2, ?3)",
                params![group.id as i64, member_position as i64, *channel as i64],
            )?;
        }
    }
    Ok(())
}

fn read_groups(conn: &Connection) -> rusqlite::Result<Vec<Group>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, color_r, color_g, color_b, color_a FROM groups ORDER BY position",
    )?;
    let mut member_stmt =
        conn.prepare("SELECT channel FROM group_members WHERE group_id = ?1 ORDER BY position")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    let mut groups = Vec::new();
    for row in rows {
        let (id, name, r, g, b, a) = row?;
        let members = member_stmt
            .query_map(params![id], |row| Ok(row.get::<_, i64>(0)? as u16))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        groups.push(Group {
            id: id as u32,
            name,
            color: GroupColor::new(r as u8, g as u8, b as u8, a as u8),
            members,
        });
    }
    Ok(groups)
}

fn write_snapshots(conn: &Connection, snapshots: &[Snapshot]) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM snapshots", [])?;
    conn.execute("DELETE FROM snapshot_members", [])?;
    conn.execute("DELETE FROM snapshot_member_alert_overrides", [])?;
    for (position, snapshot) in snapshots.iter().enumerate() {
        conn.execute(
            "INSERT INTO snapshots (id, position, group_id, name, color_r, color_g, color_b, color_a)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                snapshot.id as i64,
                position as i64,
                snapshot.group as i64,
                snapshot.name,
                snapshot.color.r as i64,
                snapshot.color.g as i64,
                snapshot.color.b as i64,
                snapshot.color.a as i64,
            ],
        )?;
        for (member_position, member) in snapshot.members.iter().enumerate() {
            conn.execute(
                "INSERT INTO snapshot_members
                    (snapshot_id, position, channel, name, mic_check_reset_policy)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    snapshot.id as i64,
                    member_position as i64,
                    member.channel as i64,
                    member.name,
                    reset_policy_text(member.mic_check_reset_policy),
                ],
            )?;
            if let Some(overrides) = member.alert_overrides {
                let (peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm) =
                    overrides.to_columns();
                conn.execute(
                    "INSERT INTO snapshot_member_alert_overrides
                        (snapshot_id, position, peak_dbfs, fd_score, silence_dbfs,
                         silence_hold_s, battery_min, rf_min_dbm)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        snapshot.id as i64,
                        member_position as i64,
                        peak_dbfs as f64,
                        fd_score as i64,
                        silence_dbfs as f64,
                        silence_hold_s as i64,
                        battery_min as i64,
                        rf_min_dbm as i64,
                    ],
                )?;
            }
        }
    }
    Ok(())
}

fn read_snapshots(conn: &Connection) -> rusqlite::Result<Vec<Snapshot>> {
    let mut stmt = conn.prepare(
        "SELECT id, group_id, name, color_r, color_g, color_b, color_a
         FROM snapshots ORDER BY position",
    )?;
    let mut member_stmt = conn.prepare(
        "SELECT position, channel, name, mic_check_reset_policy
         FROM snapshot_members WHERE snapshot_id = ?1 ORDER BY position",
    )?;
    let mut override_stmt = conn.prepare(
        "SELECT peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm
         FROM snapshot_member_alert_overrides WHERE snapshot_id = ?1 AND position = ?2",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    let mut snapshots = Vec::new();
    for row in rows {
        let (id, group_id, name, r, g, b, a) = row?;
        let member_rows = member_stmt
            .query_map(params![id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut members = Vec::with_capacity(member_rows.len());
        for (position, channel, name, reset_policy) in member_rows {
            let alert_overrides = override_stmt
                .query_row(params![id, position], |row| {
                    Ok(AlertThresholdsColumns {
                        peak_dbfs: row.get::<_, f64>(0)? as f32,
                        fd_score: row.get::<_, i64>(1)? as u8,
                        silence_dbfs: row.get::<_, f64>(2)? as f32,
                        silence_hold_s: row.get::<_, i64>(3)? as u16,
                        battery_min: row.get::<_, i64>(4)? as u8,
                        rf_min_dbm: row.get::<_, i64>(5)? as i16,
                    })
                })
                .optional()?
                .map(|c| {
                    crate::alerts::AlertThresholds::from_columns(
                        c.peak_dbfs,
                        c.fd_score,
                        c.silence_dbfs,
                        c.silence_hold_s,
                        c.battery_min,
                        c.rf_min_dbm,
                    )
                });
            members.push(MemberState {
                channel: channel as u16,
                name,
                alert_overrides,
                mic_check_reset_policy: reset_policy_from_text(&reset_policy)?,
            });
        }
        snapshots.push(Snapshot {
            id: id as u32,
            group: group_id as u32,
            name,
            color: GroupColor::new(r as u8, g as u8, b as u8, a as u8),
            members,
        });
    }
    Ok(snapshots)
}

/// Plain field bag for a `query_row` closure — `AlertThresholds::from_columns`
/// takes its arguments positionally, so this just holds them until the
/// closure returns.
struct AlertThresholdsColumns {
    peak_dbfs: f32,
    fd_score: u8,
    silence_dbfs: f32,
    silence_hold_s: u16,
    battery_min: u8,
    rf_min_dbm: i16,
}

fn write_notebook(conn: &Connection, notebook: &Notebook) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM notebook_entries", [])?;
    conn.execute("DELETE FROM notebook_tags", [])?;
    for entry in notebook.entries() {
        let (target_kind, target_channel, target_actor) = note_target_columns(&entry.target);
        conn.execute(
            "INSERT INTO notebook_entries
                (id, at, author, text, auto, target_kind, target_channel, target_actor, mic_asset)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                entry.id as i64,
                entry.at as i64,
                entry.author,
                entry.text,
                entry.auto,
                target_kind,
                target_channel,
                target_actor,
                entry.mic_asset.map(|v| v as i64),
            ],
        )?;
        for (position, tag) in entry.tags.iter().enumerate() {
            conn.execute(
                "INSERT INTO notebook_tags (entry_id, position, tag) VALUES (?1, ?2, ?3)",
                params![entry.id as i64, position as i64, tag],
            )?;
        }
    }
    Ok(())
}

fn read_notebook(conn: &Connection) -> rusqlite::Result<Notebook> {
    let mut stmt = conn.prepare(
        "SELECT id, at, author, text, auto, target_kind, target_channel, target_actor, mic_asset
         FROM notebook_entries ORDER BY id",
    )?;
    let mut tag_stmt =
        conn.prepare("SELECT tag FROM notebook_tags WHERE entry_id = ?1 ORDER BY position")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, bool>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<i64>>(6)?,
            row.get::<_, Option<i64>>(7)?,
            row.get::<_, Option<i64>>(8)?,
        ))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, at, author, text, auto, target_kind, target_channel, target_actor, mic_asset) =
            row?;
        let tags = tag_stmt
            .query_map(params![id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        entries.push(NotebookEntry {
            id: id as u64,
            at: at as u64,
            author,
            text,
            tags,
            auto,
            target: note_target_from_columns(&target_kind, target_channel, target_actor)?,
            mic_asset: mic_asset.map(|v| v as u32),
        });
    }
    Ok(Notebook::from_entries(entries))
}

fn write_actor_library(conn: &Connection, library: &ActorLibrary) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM actors", [])?;
    conn.execute("DELETE FROM actor_notes", [])?;
    for (position, entry) in library.actors.iter().enumerate() {
        conn.execute(
            "INSERT INTO actors (id, position, name, role, photo, pronouns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                entry.id as i64,
                position as i64,
                entry.profile.name,
                entry.profile.role,
                entry.profile.photo,
                entry.profile.pronouns,
            ],
        )?;
        for (note_position, note_id) in entry.profile.notes.iter().enumerate() {
            conn.execute(
                "INSERT INTO actor_notes (actor_id, position, note_id) VALUES (?1, ?2, ?3)",
                params![entry.id as i64, note_position as i64, *note_id as i64],
            )?;
        }
    }
    Ok(())
}

fn read_actor_library(conn: &Connection) -> rusqlite::Result<ActorLibrary> {
    let mut stmt =
        conn.prepare("SELECT id, name, role, photo, pronouns FROM actors ORDER BY position")?;
    let mut notes_stmt =
        conn.prepare("SELECT note_id FROM actor_notes WHERE actor_id = ?1 ORDER BY position")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut actors = Vec::new();
    for row in rows {
        let (id, name, role, photo, pronouns) = row?;
        let notes = notes_stmt
            .query_map(params![id], |row| Ok(row.get::<_, i64>(0)? as u64))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        actors.push(ActorEntry {
            id: id as u32,
            profile: ActorProfile {
                name,
                role,
                photo,
                pronouns,
                notes,
            },
        });
    }
    Ok(ActorLibrary { actors })
}

impl Project {
    pub fn load(path: &Path) -> Result<Self, ProjectError> {
        let conn = Connection::open(path)?;
        ensure_schema(&conn)?;
        Self::read_from(&conn)
    }

    /// Writes every table this type owns via `conn` — callers already
    /// inside a transaction (`ShowFile::save`) pass it a `Transaction`,
    /// which derefs to `Connection`.
    pub fn write_to(&self, conn: &Connection) -> Result<(), ProjectError> {
        write_patch(conn, &self.patch)?;
        write_output_patch(conn, &self.output_patch)?;
        write_ltc(conn, &self.ltc)?;
        write_channels(conn, &self.channels)?;
        write_marked_events(conn, &self.marked_events)?;
        write_telemetry_sources(conn, &self.telemetry_sources)?;
        write_bindings(conn, &self.bindings)?;
        write_mic_inventory(conn, &self.mic_inventory)?;
        write_groups(conn, &self.groups)?;
        write_snapshots(conn, &self.snapshots)?;
        write_notebook(conn, &self.notebook)?;
        write_actor_library(conn, &self.actor_library)?;
        Ok(())
    }

    pub fn read_from(conn: &Connection) -> Result<Self, ProjectError> {
        Ok(Project {
            patch: read_patch(conn)?,
            output_patch: read_output_patch(conn)?,
            ltc: read_ltc(conn)?,
            channels: read_channels(conn)?,
            marked_events: read_marked_events(conn)?,
            telemetry_sources: read_telemetry_sources(conn)?,
            bindings: read_bindings(conn)?,
            mic_inventory: read_mic_inventory(conn)?,
            groups: read_groups(conn)?,
            snapshots: read_snapshots(conn)?,
            notebook: read_notebook(conn)?,
            actor_library: read_actor_library(conn)?,
        })
    }

    /// Writes the project to a fresh SQLite database at a temp path next to
    /// `path`, rotating any existing file to `<name>.bak` first, then
    /// renames the temp file into place — a crash mid-write can never even
    /// touch the file `path` currently points at, on top of SQLite's own
    /// transactional durability.
    pub fn save(&self, path: &Path) -> Result<(), ProjectError> {
        if path.exists() {
            fs::copy(path, backup_path(path))?;
        }
        let tmp = path.with_extension("mictrace.tmp");
        {
            let mut conn = Connection::open(&tmp)?;
            ensure_schema(&conn)?;
            let tx = conn.transaction()?;
            self.write_to(&tx)?;
            tx.commit()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Removes a library actor and clears every channel link pointing at
    /// it, so a removal can never leave a dangling `actor_link` behind
    /// (`crate::actor::ActorLibrary::remove`'s own doc comment).
    pub fn remove_actor(&mut self, id: crate::actor::ActorId) {
        self.actor_library.remove(id);
        crate::actor::unlink_actor(&mut self.channels, id);
    }
}

/// Tracks a "dirty since" timestamp and reports (once) when the 2 s autosave
/// debounce (spec/01-architecture.md) has elapsed. Takes an explicit `Instant`
/// rather than reading the clock itself so tests don't need to sleep.
pub struct Autosave {
    debounce: Duration,
    pending_since: Option<Instant>,
}

impl Autosave {
    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            debounce,
            pending_since: None,
        }
    }

    pub fn new() -> Self {
        Self::with_debounce(Duration::from_secs(2))
    }

    /// Call whenever the project changes. The debounce window starts on the
    /// *first* change since the last save, not restarted by every keystroke.
    pub fn mark_dirty_at(&mut self, now: Instant) {
        if self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
    }

    /// Whether a change is still waiting out the debounce window — i.e.
    /// whether the caller should keep polling [`Self::should_save_at`]
    /// (and keep its event loop awake to do so).
    pub fn is_pending(&self) -> bool {
        self.pending_since.is_some()
    }

    /// Drops any pending change without saving — for when it stops
    /// mattering before the debounce fires: the edit was reverted, or a
    /// manual save already wrote everything.
    pub fn clear(&mut self) {
        self.pending_since = None;
    }

    /// Call periodically (e.g. once per UI frame). Returns `true` exactly
    /// once when the debounce window has elapsed, clearing the pending state.
    pub fn should_save_at(&mut self, now: Instant) -> bool {
        match self.pending_since {
            Some(since) if now.duration_since(since) >= self.debounce => {
                self.pending_since = None;
                true
            }
            _ => false,
        }
    }
}

impl Default for Autosave {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique per call — PID plus a process-wide counter, not a timestamp:
    /// two parallel test threads can read identical `SystemTime` nanos, and
    /// colliding paths also collide on `save`'s derived `.tmp` file (one
    /// thread's rename consumes the other's temp file).
    fn temp_path(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "mictrace-test-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn save_then_load_round_trips() {
        let path = temp_path("round-trip.mictrace");
        let mut project = Project::default();
        project.patch.set(1, 1);
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ltc_config_persists_and_is_absent_by_default() {
        let path = temp_path("ltc-round-trip.mictrace");
        let project = Project {
            ltc: LtcConfig {
                source_input: Some(31),
                fps_override: Some(Fps::Fps2997Df),
            },
            ..Project::default()
        };
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.ltc, project.ltc);
        let _ = fs::remove_file(&path);

        // An empty project (no LTC ever configured) loads as "no source,
        // auto fps".
        let empty_path = temp_path("ltc-default.mictrace");
        Project::default().save(&empty_path).expect("save default");
        let bare = Project::load(&empty_path).expect("load default");
        assert_eq!(bare.ltc, LtcConfig::default());
        let _ = fs::remove_file(&empty_path);
    }

    #[test]
    fn marked_events_persist_in_project_file() {
        use crate::marked_events::{FaultClass, FeatureSample, FeatureSlice};
        use std::collections::HashMap;

        let path = temp_path("marked-events-round-trip.mictrace");
        let mut mic_links = HashMap::new();
        mic_links.insert(1u16, 7u32);

        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });
        project.marked_events.push(MarkedEvent::create(
            1,
            1,
            48_000..96_000,
            Some(FaultClass::Moisture),
            FeatureSlice::new(vec![FeatureSample {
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
            }]),
            "tech1".into(),
            60_000,
            &mic_links,
        ));

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.marked_events[0].mic, Some(7));
        assert_eq!(loaded.marked_events[0].class, Some(FaultClass::Moisture));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// Notebook entries (spec/04 §4.1) round-trip through save/load exactly
    /// like every other project field.
    #[test]
    fn notebook_persists_in_project_file() {
        use crate::notebook::NoteTarget;

        let path = temp_path("notebook-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });
        project.notebook.add_manual(
            480_000,
            "Cole",
            "buzzing on cue 12",
            NoteTarget::Channel(1),
            vec!["rf".into()],
        );
        project.notebook.add_auto(
            500_000,
            crate::notebook::AUTO_AUTHOR,
            "Mic check complete 1/1",
            Vec::new(),
            NoteTarget::Show,
            None,
        );

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.notebook.entries().len(), 2);
        assert!(!loaded.notebook.entries()[0].auto);
        assert!(loaded.notebook.entries()[1].auto);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// The actor library (spec/04 §4.1) and each channel's `actor_link` into
    /// it round-trip through save/load exactly like every other project
    /// field.
    #[test]
    fn actor_library_and_link_persist_in_project_file() {
        use crate::actor::ActorProfile;

        let path = temp_path("actor-round-trip.mictrace");
        let mut project = Project::default();
        let id = project.actor_library.add(ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: Some("she/her".into()),
            notes: vec![],
        });
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: Some(id),
            spare: false,
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.channels[0].actor_link, Some(id));
        assert_eq!(
            loaded
                .actor_library
                .profile_for(loaded.channels[0].actor_link)
                .map(|p| p.name.as_str()),
            Some("Anna")
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// One actor on a primary and a spare channel survives save/load, and
    /// a file written before `channels.spare` existed gains the column.
    #[test]
    fn spare_flag_persists_and_old_files_migrate() {
        use crate::actor::ActorProfile;

        let mut project = Project::default();
        let anna = project.actor_library.add(ActorProfile::new("Anna", "Lead"));
        project.channels.push(ChannelEntry {
            id: 1,
            actor_link: Some(anna),
            ..Default::default()
        });
        project.channels.push(ChannelEntry {
            id: 2,
            actor_link: Some(anna),
            spare: true,
            ..Default::default()
        });
        let path = temp_path("spare-roundtrip");
        project.save(&path).expect("save");
        assert_eq!(Project::load(&path).expect("load"), project);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));

        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch(
            "CREATE TABLE channels (id INTEGER PRIMARY KEY, position INTEGER NOT NULL, \
             name TEXT NOT NULL, mic_link INTEGER, mic_check_state TEXT NOT NULL, \
             mic_check_by TEXT, mic_check_at INTEGER, actor_link INTEGER);",
        )
        .expect("old schema");
        ensure_schema(&conn).expect("migrate");
        ensure_schema(&conn).expect("idempotent");
        let has_spare = conn
            .prepare("SELECT 1 FROM pragma_table_info('channels') WHERE name = 'spare'")
            .expect("prepare")
            .exists([])
            .expect("query");
        assert!(has_spare);
    }

    /// Removing an actor clears every link pointing at it, so a removal can
    /// never leave a channel holding a dangling id
    /// ([`Project::remove_actor`]).
    #[test]
    fn remove_actor_clears_the_channels_that_linked_to_it() {
        use crate::actor::ActorProfile;

        let mut project = Project::default();
        let anna = project.actor_library.add(ActorProfile::new("Anna", "Lead"));
        let bo = project.actor_library.add(ActorProfile::new("Bo", "Swing"));
        project.channels.push(ChannelEntry {
            id: 1,
            actor_link: Some(anna),
            spare: false,
            ..Default::default()
        });
        project.channels.push(ChannelEntry {
            id: 2,
            actor_link: Some(bo),
            spare: false,
            ..Default::default()
        });

        project.remove_actor(anna);

        assert_eq!(project.channels[0].actor_link, None);
        assert_eq!(project.channels[1].actor_link, Some(bo));
        assert_eq!(project.actor_library.actors.len(), 1);
    }

    /// Groups (spec/04 §4.1) and their snapshots (spec/04 §4.4) round-trip
    /// through save/load exactly like every other project field.
    #[test]
    fn groups_and_snapshots_persist_in_project_file() {
        use crate::groups::{Group, GroupColor, MemberState, Snapshot};

        let path = temp_path("groups-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });
        project.groups.push(Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1],
        });
        project.snapshots.push(Snapshot {
            id: 0,
            group: 0,
            name: "Act 1 cast".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![MemberState {
                channel: 1,
                name: "Lav 12".into(),
                alert_overrides: None,
                mic_check_reset_policy: crate::groups::MicCheckResetPolicy::default(),
            }],
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.groups.len(), 1);
        assert_eq!(loaded.snapshots.len(), 1);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// A snapshot member's alert-threshold override round-trips as
    /// `Some(...)`, distinct from a member with no override at all.
    #[test]
    fn snapshot_member_alert_override_persists() {
        use crate::alerts::AlertThresholds;
        use crate::groups::{Group, GroupColor, MemberState, Snapshot};

        let path = temp_path("snapshot-override-round-trip.mictrace");
        let mut project = Project::default();
        project.groups.push(Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1, 2],
        });
        project.snapshots.push(Snapshot {
            id: 0,
            group: 0,
            name: "Act 1 cast".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![
                MemberState {
                    channel: 1,
                    name: "Lav 12".into(),
                    alert_overrides: Some(AlertThresholds {
                        fd_score: 80,
                        ..AlertThresholds::default()
                    }),
                    mic_check_reset_policy: crate::groups::MicCheckResetPolicy::Preserve,
                },
                MemberState {
                    channel: 2,
                    name: "Lav 13".into(),
                    alert_overrides: None,
                    mic_check_reset_policy: crate::groups::MicCheckResetPolicy::default(),
                },
            ],
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(
            loaded.snapshots[0].members[0]
                .alert_overrides
                .map(|t| t.fd_score),
            Some(80)
        );
        assert_eq!(loaded.snapshots[0].members[1].alert_overrides, None);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// Per-channel `mic_check` (spec/04 §4.2) round-trips through save/load
    /// exactly like every other project field.
    #[test]
    fn mic_check_persists_in_project_file() {
        let path = temp_path("mic-check-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: CheckState::Checked {
                by: "Cole".into(),
                at: 480_000,
            },
            actor_link: None,
            spare: false,
        });
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(
            loaded.channels[0].mic_check,
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000
            }
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// Mic inventory (spec/04 §4.7) and per-channel `mic_link` round-trip
    /// through save/load exactly like every other project field.
    #[test]
    fn mic_inventory_and_mic_link_persist_in_project_file() {
        use crate::mic_inventory::{Date, ShowFingerprint};

        let path = temp_path("mic-inventory-round-trip.mictrace");
        let mut project = Project::default();
        let mic_id = project.mic_inventory.add("H-14", "DPA 4061");
        project
            .mic_inventory
            .get_mut(mic_id)
            .unwrap()
            .push_fingerprint(ShowFingerprint {
                date: Date::from_ymd(2026, 1, 1),
                spectral_tilt: 0.3,
                hf_ratio: 0.3,
                noise_floor_dbfs: -65.0,
                rel_sensitivity_db: 0.0,
                clicks_per_hour: 1.0,
                qualified_secs: 3600,
            });
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: Some(mic_id),
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.channels[0].mic_link, Some(mic_id));
        assert_eq!(loaded.mic_inventory.assets.len(), 1);
        assert_eq!(loaded.mic_inventory.assets[0].fingerprint.len(), 1);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// Telemetry sources (spec/04 §4.5/§4.6) round-trip through save/load,
    /// across all three `TelemetrySourceKind` variants.
    #[test]
    fn telemetry_sources_and_bindings_persist_in_project_file() {
        let path = temp_path("telemetry-round-trip.mictrace");
        let mut project = Project::default();
        project.telemetry_sources.push(TelemetrySourceConfig {
            source_id: "mock:demo".into(),
            label: "Demo".into(),
            kind: TelemetrySourceKind::MockDemo { channels: 8 },
        });
        project.telemetry_sources.push(TelemetrySourceConfig {
            source_id: "shure:1".into(),
            label: "Shure ULX-D".into(),
            kind: TelemetrySourceKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::UlxQlx,
                channels: 4,
            },
        });
        project.telemetry_sources.push(TelemetrySourceConfig {
            source_id: "senn:1".into(),
            label: "Sennheiser EW-DX".into(),
            kind: TelemetrySourceKind::SennheiserSsc {
                host: "10.0.0.6".into(),
                port: 45,
                family: SennheiserSscFamily::EwDx,
                channels: 2,
            },
        });
        project.bindings.set(1, "mock:demo", 0);

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.bindings.channel_for("mock:demo", 0), Some(1));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    #[test]
    fn second_save_rotates_previous_into_bak() {
        let path = temp_path("rotate-bak.mictrace");
        let mut first = Project::default();
        first.channels.push(ChannelEntry {
            id: 1,
            name: "First".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });
        first.save(&path).expect("first save");

        let mut second = first.clone();
        second.channels[0].name = "Second".into();
        second.save(&path).expect("second save");

        let bak_path = backup_path(&path);
        let bak = Project::load(&bak_path).expect("load backup");
        assert_eq!(bak.channels[0].name, "First");
        let current = Project::load(&path).expect("load current");
        assert_eq!(current.channels[0].name, "Second");

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&bak_path);
    }

    #[test]
    fn autosave_pending_reads_back_and_clear_disarms() {
        let mut autosave = Autosave::with_debounce(Duration::from_secs(2));
        assert!(!autosave.is_pending());
        let t0 = Instant::now();
        autosave.mark_dirty_at(t0);
        assert!(autosave.is_pending());
        autosave.clear();
        assert!(!autosave.is_pending());
        assert!(
            !autosave.should_save_at(t0 + Duration::from_secs(3)),
            "a cleared pending change must not fire"
        );
    }

    #[test]
    fn autosave_waits_for_debounce_then_fires_once() {
        let t0 = Instant::now();
        let mut autosave = Autosave::with_debounce(Duration::from_secs(2));
        autosave.mark_dirty_at(t0);

        assert!(!autosave.should_save_at(t0 + Duration::from_millis(500)));
        assert!(autosave.should_save_at(t0 + Duration::from_secs(3)));
        // Fires only once; subsequent polls are false until marked dirty again.
        assert!(!autosave.should_save_at(t0 + Duration::from_secs(4)));
    }

    #[test]
    fn autosave_ignores_repeated_dirty_marks_within_window() {
        let t0 = Instant::now();
        let mut autosave = Autosave::with_debounce(Duration::from_secs(2));
        autosave.mark_dirty_at(t0);
        // A second edit 1s later must not push the window back to t0+1s+2s.
        autosave.mark_dirty_at(t0 + Duration::from_secs(1));
        assert!(autosave.should_save_at(t0 + Duration::from_millis(2100)));
    }
}
