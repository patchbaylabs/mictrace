//! "Show file" persistence (pulled forward from its later-milestone home —
//! see `TODO.md`'s cross-cutting entry — because testing needs channel
//! names/patch/settings to survive an app restart well before M4/M5 land).
//!
//! Wraps `mictrace_core::project::Project` (channel names, patch, marked
//! events — already spec'd and persisted per spec/04 §4.6) together with the
//! desktop-only settings an operator would otherwise have to re-enter every
//! session: audio device/buffer picks and alert thresholds/sound levels.
//! `AudioSettings`/`AlertSoundSettings` are desktop UI state, not core
//! domain state, so they can't live on `Project` itself without violating
//! this codebase's `engine ← core ← desktop` dependency direction
//! (AGENTS.md) — this wrapper is what keeps them in one file without that.
//!
//! One SQLite database, same atomic-write-plus-`.bak`-rotation discipline as
//! `Project::save` (spec/01 §persistence) — `Project` owns its own tables
//! (`mictrace_core::project::ensure_schema`/`write_to`/`read_from`) and this
//! module layers its own desktop-only tables into the same file/transaction,
//! the SQL-level equivalent of the old JSON wrapper's `#[serde(flatten)]`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use mictrace_core::alerts::AlertThresholds;
use mictrace_core::groups::GroupId;
use mictrace_core::project::{Project, ProjectError};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::alerts_panel::{AlertSoundSettings, SoundLevel, ALERT_KIND_COUNT};
use crate::card_photo::{AppearanceSettings, CardLabel, PhotoStyle};
use crate::channel_card::CardZoom;
use crate::network_settings::{ListenSettings, OscBridgeSettings};
use crate::settings::AudioSettings;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShowFile {
    #[serde(flatten)]
    pub project: Project,
    #[serde(default)]
    pub audio_settings: AudioSettings,
    #[serde(default)]
    pub alert_thresholds: AlertThresholds,
    /// Settings→Alerts' per-group override matrix (spec/05 §5.9, spec/04
    /// §4.1's group leg) — absent groups use `alert_thresholds`. Keyed by
    /// `GroupId`; an entry whose group no longer exists is harmless (the
    /// resolver only ever looks up live group ids) but the app prunes on
    /// group removal anyway.
    #[serde(default)]
    pub alert_group_overrides: HashMap<GroupId, AlertThresholds>,
    #[serde(default)]
    pub alert_sound_settings: AlertSoundSettings,
    /// Settings→Network's "Listen on" interface picker
    /// (`network_settings::ListenSettings`'s doc comment covers why this
    /// machine-specific setting is still persisted here, matching
    /// `audio_settings`).
    #[serde(default)]
    pub network_listen: ListenSettings,
    /// Settings→Network's OSC bridge sub-section (spec/03 §3.8, TODO
    /// M5.15) — `OscBridgeSettings`'s own doc comment covers why this is
    /// persisted here alongside `network_listen`.
    #[serde(default)]
    pub osc_bridge: OscBridgeSettings,
    /// Settings→Appearance's card photo style + global opacity (spec/05
    /// §5.2/§5.9, TODO M5.12) -- `AppearanceSettings`'s own doc comment
    /// covers why a "global" setting still persists per-show rather than
    /// in a separate per-machine config this codebase doesn't have.
    #[serde(default)]
    pub appearance_settings: AppearanceSettings,
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("show.mictrace")
        .to_string();
    name.push_str(".bak");
    path.with_file_name(name)
}

// --- Desktop-owned schema ----------------------------------------------------

const DESKTOP_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS audio_settings (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    input_device TEXT,
    output_device TEXT,
    buffer_frames INTEGER,
    active_input_channels INTEGER,
    start_audio_on_launch INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS alert_thresholds (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    peak_dbfs REAL NOT NULL,
    fd_score INTEGER NOT NULL,
    silence_dbfs REAL NOT NULL,
    silence_hold_s INTEGER NOT NULL,
    battery_min INTEGER NOT NULL,
    rf_min_dbm INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS alert_group_overrides (
    group_id INTEGER PRIMARY KEY,
    peak_dbfs REAL NOT NULL,
    fd_score INTEGER NOT NULL,
    silence_dbfs REAL NOT NULL,
    silence_hold_s INTEGER NOT NULL,
    battery_min INTEGER NOT NULL,
    rf_min_dbm INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS alert_sound_settings (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    peak TEXT NOT NULL,
    fd TEXT NOT NULL,
    silence TEXT NOT NULL,
    battery TEXT NOT NULL DEFAULT 'Off',
    rf TEXT NOT NULL DEFAULT 'Off',
    disabled_mask INTEGER NOT NULL DEFAULT 0,
    auto_clear_s TEXT NOT NULL DEFAULT '0,0,0,0,0,0',
    interference TEXT NOT NULL DEFAULT 'Off'
);

CREATE TABLE IF NOT EXISTS network_listen (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    all_interfaces INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS network_listen_addrs (
    position INTEGER PRIMARY KEY,
    addr TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS osc_bridge (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    enabled INTEGER NOT NULL,
    port INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS osc_bridge_allowlist (
    position INTEGER PRIMARY KEY,
    addr TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS osc_bridge_alert_targets (
    position INTEGER PRIMARY KEY,
    target TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS appearance_settings (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    photo_style TEXT NOT NULL,
    photo_opacity REAL NOT NULL,
    card_label TEXT NOT NULL,
    card_zoom TEXT NOT NULL
);
"#;

fn ensure_desktop_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(DESKTOP_SCHEMA_SQL)?;
    // Show files written before `start_audio_on_launch` existed.
    let has_column = conn
        .prepare("SELECT 1 FROM pragma_table_info('audio_settings') WHERE name = 'start_audio_on_launch'")?
        .exists([])?;
    if !has_column {
        conn.execute(
            "ALTER TABLE audio_settings ADD COLUMN start_audio_on_launch INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // Show files written before Battery/RF sound and per-kind disable existed.
    let has_column = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('alert_sound_settings') WHERE name = 'disabled_mask'",
        )?
        .exists([])?;
    if !has_column {
        conn.execute_batch(
            "ALTER TABLE alert_sound_settings ADD COLUMN battery TEXT NOT NULL DEFAULT 'Off';
             ALTER TABLE alert_sound_settings ADD COLUMN rf TEXT NOT NULL DEFAULT 'Off';
             ALTER TABLE alert_sound_settings ADD COLUMN disabled_mask INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    // Show files written before per-kind alert auto-clear existed.
    let has_column = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('alert_sound_settings') WHERE name = 'auto_clear_s'",
        )?
        .exists([])?;
    if !has_column {
        conn.execute(
            "ALTER TABLE alert_sound_settings ADD COLUMN auto_clear_s TEXT NOT NULL DEFAULT '0,0,0,0,0'",
            [],
        )?;
    }
    // Show files written before the Interference alert kind existed. Their
    // five-entry `auto_clear_s` reads fine: `auto_clear_from_text` pads.
    let has_column = conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('alert_sound_settings') WHERE name = 'interference'",
        )?
        .exists([])?;
    if !has_column {
        conn.execute(
            "ALTER TABLE alert_sound_settings ADD COLUMN interference TEXT NOT NULL DEFAULT 'Off'",
            [],
        )?;
    }
    Ok(())
}

/// `auto_clear_s` as stored: comma-separated seconds in `AlertKind` index
/// order. Malformed or missing entries (a show saved before a kind existed)
/// read as 0 (never) rather than failing the whole show load.
fn auto_clear_to_text(v: [u16; ALERT_KIND_COUNT]) -> String {
    v.map(|n| n.to_string()).join(",")
}

fn auto_clear_from_text(text: &str) -> [u16; ALERT_KIND_COUNT] {
    let mut out = [0u16; ALERT_KIND_COUNT];
    for (slot, part) in out.iter_mut().zip(text.split(',')) {
        *slot = part.trim().parse().unwrap_or(0);
    }
    out
}

fn unknown_variant(context: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        format!("unrecognized {context}: {value:?}").into(),
    )
}

fn sound_level_text(level: SoundLevel) -> &'static str {
    match level {
        SoundLevel::Off => "Off",
        SoundLevel::Soft => "Soft",
        SoundLevel::Loud => "Loud",
    }
}

fn sound_level_from_text(s: &str) -> rusqlite::Result<SoundLevel> {
    Ok(match s {
        "Off" => SoundLevel::Off,
        "Soft" => SoundLevel::Soft,
        "Loud" => SoundLevel::Loud,
        other => return Err(unknown_variant("sound level", other)),
    })
}

fn photo_style_text(style: PhotoStyle) -> &'static str {
    match style {
        PhotoStyle::Thumbnail => "Thumbnail",
        PhotoStyle::FullBleed => "FullBleed",
    }
}

fn photo_style_from_text(s: &str) -> rusqlite::Result<PhotoStyle> {
    Ok(match s {
        "Thumbnail" => PhotoStyle::Thumbnail,
        "FullBleed" => PhotoStyle::FullBleed,
        other => return Err(unknown_variant("photo_style", other)),
    })
}

fn card_label_text(label: CardLabel) -> &'static str {
    match label {
        CardLabel::ActorName => "ActorName",
        CardLabel::ActorRole => "ActorRole",
    }
}

fn card_label_from_text(s: &str) -> rusqlite::Result<CardLabel> {
    Ok(match s {
        "ActorName" => CardLabel::ActorName,
        "ActorRole" => CardLabel::ActorRole,
        other => return Err(unknown_variant("card_label", other)),
    })
}

fn card_zoom_text(zoom: CardZoom) -> &'static str {
    match zoom {
        CardZoom::Micro => "Micro",
        CardZoom::Small => "Small",
        CardZoom::Normal => "Normal",
        CardZoom::Large => "Large",
    }
}

fn card_zoom_from_text(s: &str) -> rusqlite::Result<CardZoom> {
    Ok(match s {
        "Micro" => CardZoom::Micro,
        "Small" => CardZoom::Small,
        "Normal" => CardZoom::Normal,
        "Large" => CardZoom::Large,
        other => return Err(unknown_variant("card_zoom", other)),
    })
}

fn write_alert_thresholds_singleton(
    conn: &Connection,
    thresholds: &AlertThresholds,
) -> rusqlite::Result<()> {
    let (peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm) =
        thresholds.to_columns();
    conn.execute(
        "INSERT OR REPLACE INTO alert_thresholds
            (id, peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm)
         VALUES (0, ?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            peak_dbfs as f64,
            fd_score as i64,
            silence_dbfs as f64,
            silence_hold_s as i64,
            battery_min as i64,
            rf_min_dbm as i64,
        ],
    )?;
    Ok(())
}

fn write_alert_group_override(
    conn: &Connection,
    group_id: GroupId,
    thresholds: &AlertThresholds,
) -> rusqlite::Result<()> {
    let (peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm) =
        thresholds.to_columns();
    conn.execute(
        "INSERT INTO alert_group_overrides
            (group_id, peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            group_id as i64,
            peak_dbfs as f64,
            fd_score as i64,
            silence_dbfs as f64,
            silence_hold_s as i64,
            battery_min as i64,
            rf_min_dbm as i64,
        ],
    )?;
    Ok(())
}

fn read_alert_thresholds_row(row: &rusqlite::Row) -> rusqlite::Result<AlertThresholds> {
    Ok(AlertThresholds::from_columns(
        row.get::<_, f64>(0)? as f32,
        row.get::<_, i64>(1)? as u8,
        row.get::<_, f64>(2)? as f32,
        row.get::<_, i64>(3)? as u16,
        row.get::<_, i64>(4)? as u8,
        row.get::<_, i64>(5)? as i16,
    ))
}

fn write_desktop_settings(show: &ShowFile, conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO audio_settings
            (id, input_device, output_device, buffer_frames, active_input_channels,
             start_audio_on_launch)
         VALUES (0, ?1, ?2, ?3, ?4, ?5)",
        params![
            show.audio_settings.input_device,
            show.audio_settings.output_device,
            show.audio_settings.buffer_frames.map(|v| v as i64),
            show.audio_settings.active_input_channels.map(|v| v as i64),
            show.audio_settings.start_audio_on_launch,
        ],
    )?;

    write_alert_thresholds_singleton(conn, &show.alert_thresholds)?;

    conn.execute("DELETE FROM alert_group_overrides", [])?;
    for (group_id, thresholds) in &show.alert_group_overrides {
        write_alert_group_override(conn, *group_id, thresholds)?;
    }

    conn.execute(
        "INSERT OR REPLACE INTO alert_sound_settings
            (id, peak, fd, silence, battery, rf, disabled_mask, auto_clear_s, interference)
            VALUES (0, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            sound_level_text(show.alert_sound_settings.peak),
            sound_level_text(show.alert_sound_settings.fd),
            sound_level_text(show.alert_sound_settings.silence),
            sound_level_text(show.alert_sound_settings.battery),
            sound_level_text(show.alert_sound_settings.rf),
            show.alert_sound_settings.disabled_mask,
            auto_clear_to_text(show.alert_sound_settings.auto_clear_s),
            sound_level_text(show.alert_sound_settings.interference),
        ],
    )?;

    conn.execute(
        "INSERT OR REPLACE INTO network_listen (id, all_interfaces) VALUES (0, ?1)",
        params![show.network_listen.all_interfaces],
    )?;
    conn.execute("DELETE FROM network_listen_addrs", [])?;
    for (position, addr) in show.network_listen.selected.iter().enumerate() {
        conn.execute(
            "INSERT INTO network_listen_addrs (position, addr) VALUES (?1, ?2)",
            params![position as i64, addr.to_string()],
        )?;
    }

    conn.execute(
        "INSERT OR REPLACE INTO osc_bridge (id, enabled, port) VALUES (0, ?1, ?2)",
        params![show.osc_bridge.enabled, show.osc_bridge.port as i64],
    )?;
    conn.execute("DELETE FROM osc_bridge_allowlist", [])?;
    for (position, addr) in show.osc_bridge.allowlist.iter().enumerate() {
        conn.execute(
            "INSERT INTO osc_bridge_allowlist (position, addr) VALUES (?1, ?2)",
            params![position as i64, addr.to_string()],
        )?;
    }
    conn.execute("DELETE FROM osc_bridge_alert_targets", [])?;
    for (position, target) in show.osc_bridge.alert_targets.iter().enumerate() {
        conn.execute(
            "INSERT INTO osc_bridge_alert_targets (position, target) VALUES (?1, ?2)",
            params![position as i64, target.to_string()],
        )?;
    }

    conn.execute(
        "INSERT OR REPLACE INTO appearance_settings
            (id, photo_style, photo_opacity, card_label, card_zoom)
         VALUES (0, ?1, ?2, ?3, ?4)",
        params![
            photo_style_text(show.appearance_settings.photo_style),
            show.appearance_settings.photo_opacity as f64,
            card_label_text(show.appearance_settings.card_label),
            card_zoom_text(show.appearance_settings.card_zoom),
        ],
    )?;

    Ok(())
}

fn read_desktop_settings(conn: &Connection) -> rusqlite::Result<ShowFileSettings> {
    let audio_settings = conn
        .query_row(
            "SELECT input_device, output_device, buffer_frames, active_input_channels,
                    start_audio_on_launch
             FROM audio_settings WHERE id = 0",
            [],
            |row| {
                Ok(AudioSettings {
                    input_device: row.get(0)?,
                    output_device: row.get(1)?,
                    buffer_frames: row.get::<_, Option<i64>>(2)?.map(|v| v as u32),
                    active_input_channels: row.get::<_, Option<i64>>(3)?.map(|v| v as u16),
                    start_audio_on_launch: row.get(4)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default();

    let alert_thresholds = conn
        .query_row(
            "SELECT peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm
             FROM alert_thresholds WHERE id = 0",
            [],
            read_alert_thresholds_row,
        )
        .optional()?
        .unwrap_or_default();

    let mut stmt = conn.prepare(
        "SELECT peak_dbfs, fd_score, silence_dbfs, silence_hold_s, battery_min, rf_min_dbm, group_id
         FROM alert_group_overrides",
    )?;
    let mut alert_group_overrides = HashMap::new();
    let rows = stmt.query_map([], |row| {
        Ok((
            read_alert_thresholds_row(row)?,
            row.get::<_, i64>(6)? as GroupId,
        ))
    })?;
    for row in rows {
        let (thresholds, group_id) = row?;
        alert_group_overrides.insert(group_id, thresholds);
    }

    let alert_sound_settings = conn
        .query_row(
            "SELECT peak, fd, silence, battery, rf, disabled_mask, auto_clear_s, interference
             FROM alert_sound_settings WHERE id = 0",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, u8>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;
    let alert_sound_settings = match alert_sound_settings {
        Some((peak, fd, silence, battery, rf, disabled_mask, auto_clear, interference)) => {
            AlertSoundSettings {
                peak: sound_level_from_text(&peak)?,
                fd: sound_level_from_text(&fd)?,
                silence: sound_level_from_text(&silence)?,
                battery: sound_level_from_text(&battery)?,
                rf: sound_level_from_text(&rf)?,
                interference: sound_level_from_text(&interference)?,
                disabled_mask,
                auto_clear_s: auto_clear_from_text(&auto_clear),
            }
        }
        None => AlertSoundSettings::default(),
    };

    let all_interfaces = conn
        .query_row(
            "SELECT all_interfaces FROM network_listen WHERE id = 0",
            [],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(true);
    let mut stmt = conn.prepare("SELECT addr FROM network_listen_addrs ORDER BY position")?;
    let selected = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .map(|s| {
            s.and_then(|s| {
                s.parse().map_err(|_| {
                    rusqlite::Error::InvalidColumnType(
                        0,
                        "addr".into(),
                        rusqlite::types::Type::Text,
                    )
                })
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let network_listen = ListenSettings {
        all_interfaces,
        selected,
    };

    let osc_bridge_row = conn
        .query_row(
            "SELECT enabled, port FROM osc_bridge WHERE id = 0",
            [],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    let mut stmt = conn.prepare("SELECT addr FROM osc_bridge_allowlist ORDER BY position")?;
    let osc_allowlist = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .map(|s| {
            s.and_then(|s| {
                s.parse().map_err(|_| {
                    rusqlite::Error::InvalidColumnType(
                        0,
                        "addr".into(),
                        rusqlite::types::Type::Text,
                    )
                })
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt = conn.prepare("SELECT target FROM osc_bridge_alert_targets ORDER BY position")?;
    let osc_alert_targets = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .map(|s| {
            s.and_then(|s| {
                s.parse().map_err(|_| {
                    rusqlite::Error::InvalidColumnType(
                        0,
                        "target".into(),
                        rusqlite::types::Type::Text,
                    )
                })
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let osc_bridge = match osc_bridge_row {
        Some((enabled, port)) => OscBridgeSettings {
            enabled,
            port: port as u16,
            allowlist: osc_allowlist,
            alert_targets: osc_alert_targets,
        },
        None => OscBridgeSettings::default(),
    };

    let appearance_settings = conn
        .query_row(
            "SELECT photo_style, photo_opacity, card_label, card_zoom
             FROM appearance_settings WHERE id = 0",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let appearance_settings = match appearance_settings {
        Some((photo_style, photo_opacity, card_label, card_zoom)) => AppearanceSettings {
            photo_style: photo_style_from_text(&photo_style)?,
            photo_opacity: photo_opacity as f32,
            card_label: card_label_from_text(&card_label)?,
            card_zoom: card_zoom_from_text(&card_zoom)?,
        },
        None => AppearanceSettings::default(),
    };

    Ok(ShowFileSettings {
        audio_settings,
        alert_thresholds,
        alert_group_overrides,
        alert_sound_settings,
        network_listen,
        osc_bridge,
        appearance_settings,
    })
}

struct ShowFileSettings {
    audio_settings: AudioSettings,
    alert_thresholds: AlertThresholds,
    alert_group_overrides: HashMap<GroupId, AlertThresholds>,
    alert_sound_settings: AlertSoundSettings,
    network_listen: ListenSettings,
    osc_bridge: OscBridgeSettings,
    appearance_settings: AppearanceSettings,
}

/// Where the "last opened show" pointer lives: a plain-text file (not a
/// `.mictrace` project file itself) holding just the last show's path, so a
/// fresh launch can silently reopen it — "if it doesn't exist then start
/// new" means a missing/unreadable pointer (or a pointer to a since-deleted
/// show) is never an error, just nothing to reopen. Lives beside the app's
/// own home-relative conventions (`app.rs`'s `export_output_dir` does the
/// same `home_dir` fallback) rather than pulling in a config-dir crate for
/// one small file.
///
/// **Test isolation**: under `cfg(test)` this points at a per-process temp
/// file instead of the real home-directory one. Without that, constructing a
/// `MictraceApp` in a test silently loads whatever show the developer (or a
/// CI runner) last had open and renders it — so the suite's result depended
/// on machine state outside the repo. That is not hypothetical: a real
/// 1737x3088 headshot in a locally-opened show panicked
/// `egui::Context::load_texture` inside an unrelated widget-id test. The
/// underlying crash was worth fixing on its own merits
/// (`card_photo::MAX_TEXTURE_SIDE`), but a test should never have been
/// reading that file in the first place. Keyed on the pid so parallel test
/// binaries can't collide, and never cleaned up — it's a few bytes in the
/// system temp dir, same throwaway convention this crate's other tests use
/// for their scratch paths.
#[cfg(test)]
fn last_show_pointer_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "mictrace-test-{}-last-show-path",
        std::process::id()
    ))
}

#[cfg(not(test))]
fn last_show_pointer_path() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".mictrace")
        .join("last_show_path")
}

/// Records `path` as the show to silently reopen next launch. Called after
/// every successful Save/Save As/Open — best-effort: a failure to write the
/// pointer just means the next launch won't auto-reopen, not a user-facing
/// error.
pub fn remember_last_show_path(path: &Path) {
    let pointer = last_show_pointer_path();
    if let Some(dir) = pointer.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(pointer, path.to_string_lossy().as_bytes());
}

/// The show path recorded by the most recent `remember_last_show_path`, if
/// any pointer file exists and is non-empty.
pub fn last_show_path() -> Option<PathBuf> {
    let text = fs::read_to_string(last_show_pointer_path()).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Where the "recent shows" list lives — a sibling of
/// [`last_show_pointer_path`], one path per line, most-recently-used first.
/// Unlike the single last-show pointer (silently reopened at launch), this
/// backs the first-run setup wizard's Load screen (spec/05 §5.13, TODO
/// X.48): a technician setting up a *second* machine for the same show, or
/// resuming after starting a fresh one by mistake, needs to pick from more
/// than just "the one show that happened to be open last".
///
/// Same `cfg(test)` redirection convention as [`last_show_pointer_path`],
/// for the identical reason: a test constructing an app must never read
/// (or, worse, silently share and mutate) whatever real recents list
/// happens to exist in the developer's or CI runner's home directory.
#[cfg(test)]
fn recent_shows_pointer_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "mictrace-test-{}-recent-show-paths",
        std::process::id()
    ))
}

#[cfg(not(test))]
fn recent_shows_pointer_path() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".mictrace")
        .join("recent_show_paths")
}

/// How many recent shows the Load screen offers — enough to cover "the last
/// few productions on this machine" without the list scrolling off a
/// 760px-tall wizard screen.
const MAX_RECENT_SHOWS: usize = 8;

/// The pure MRU-insert-dedupe-cap logic, split from [`remember_recent_show_path`]
/// so it's testable against an explicit `existing` list rather than the real
/// (or even the `cfg(test)`-redirected) pointer file — `cargo test` runs
/// tests in the same binary concurrently by default, and every test in this
/// module would otherwise be reading/writing the identical fixed per-process
/// path, exactly the flake `last_show_pointer_path`'s doc comment already
/// warns a shared fixed path invites (this one just has more than one caller
/// per process, unlike the last-show pointer, which no existing test
/// round-trips).
fn insert_recent(existing: &[PathBuf], path: &Path) -> Vec<PathBuf> {
    let mut recents: Vec<PathBuf> = existing.iter().filter(|p| *p != path).cloned().collect();
    recents.insert(0, path.to_path_buf());
    recents.truncate(MAX_RECENT_SHOWS);
    recents
}

fn recent_show_paths_at(pointer: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(pointer) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .take(MAX_RECENT_SHOWS)
        .collect()
}

fn remember_recent_show_path_at(pointer: &Path, path: &Path) {
    let recents = insert_recent(&recent_show_paths_at(pointer), path);
    if let Some(dir) = pointer.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let text = recents
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let _ = fs::write(pointer, text);
}

/// Records `path` as the most-recently-used show on this machine, called
/// everywhere [`remember_last_show_path`] is (`app.rs`'s `write_show_to`/
/// `load_show_from_path`) — best-effort, same "a failure here just means a
/// worse Load-screen list, never a user-facing error" contract as the
/// last-show pointer.
pub fn remember_recent_show_path(path: &Path) {
    remember_recent_show_path_at(&recent_shows_pointer_path(), path);
}

/// The recent-shows list, most-recently-used first, capped at
/// [`MAX_RECENT_SHOWS`]. Does **not** filter out paths whose file no longer
/// exists — the first-run wizard's Load screen does that itself once it has
/// tried (and possibly failed) to read each one, since "gone" and "corrupt"
/// want the same treatment there (skip the row) but this function has no
/// business deciding that on the caller's behalf.
pub fn recent_show_paths() -> Vec<PathBuf> {
    recent_show_paths_at(&recent_shows_pointer_path())
}

// --- Show bundles ----------------------------------------------------------

/// A saved show is a **folder**, not a loose file: saving as "Tuesday
/// Rehearsal" produces
///
/// ```text
/// Tuesday Rehearsal/
///   Tuesday Rehearsal.mictrace
///   Tuesday Rehearsal.mictrace.bak   (after the second save)
///   actors/                          (headshot uploads, spec/04 §4.6)
/// ```
///
/// Headshots are stored relative to the show file's own directory
/// (`actor_photo::copy_into_project_dir`), so before this the `actors/`
/// folder and the `.bak` landed as loose siblings in whatever directory the
/// operator picked — littering a Desktop, and making a show impossible to
/// move or hand off in one piece. With the bundle, the directory *is* the
/// show: copy it to a USB stick and every headshot goes with it.
///
/// The name comes from whatever the operator typed into the macOS save
/// panel, which is the one thing they actually chose.
///
/// Returns the path of the `.mictrace` file *inside* the bundle. `None` only
/// for a path with no file name or non-UTF-8 components.
pub fn bundle_show_path(picked: &Path) -> Option<PathBuf> {
    let name = bundle_name(picked)?;
    let parent = picked.parent()?;
    // Re-saving over an existing show: the operator navigated into the
    // bundle and picked the file already in it, so the enclosing folder is
    // the bundle. Nesting another `Tuesday Rehearsal/` inside it would
    // orphan the `actors/` folder that's already there.
    if parent.file_name().and_then(|n| n.to_str()) == Some(name.as_str()) {
        return Some(parent.join(format!("{name}.mictrace")));
    }
    Some(parent.join(&name).join(format!("{name}.mictrace")))
}

/// The bundle's name, from whatever the save panel handed back.
///
/// Only a literal `.mictrace` extension is stripped. A show called
/// "Act 1.2" typed without an extension arrives as a path whose `extension()`
/// is `"2"` — treating that as an extension would silently save it as
/// "Act 1", so anything else is kept as part of the name.
fn bundle_name(picked: &Path) -> Option<String> {
    let file_name = picked.file_name()?.to_str()?;
    match picked.extension().and_then(|e| e.to_str()) {
        Some("mictrace") => Some(picked.file_stem()?.to_str()?.to_string()),
        _ => Some(file_name.to_string()),
    }
}

/// Creates the bundle directory for `show_path` (as returned by
/// [`bundle_show_path`]) along with its `actors/` subdirectory, so the
/// folder has the shape above from the very first save rather than growing
/// `actors/` only once a headshot happens to be uploaded. Existing
/// directories are left alone — re-saving over a show is not an error.
pub fn create_bundle_dirs(show_path: &Path) -> std::io::Result<()> {
    let dir = show_path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "show path has no parent directory",
        )
    })?;
    // `create_dir_all` on the nested path makes both levels in one call.
    fs::create_dir_all(dir.join(crate::actor_photo::ACTORS_DIR))
}

impl ShowFile {
    pub fn load(path: &Path) -> Result<Self, ProjectError> {
        let conn = Connection::open(path)?;
        mictrace_core::project::ensure_schema(&conn)?;
        ensure_desktop_schema(&conn)?;
        let project = Project::read_from(&conn)?;
        let settings = read_desktop_settings(&conn)?;
        Ok(ShowFile {
            project,
            audio_settings: settings.audio_settings,
            alert_thresholds: settings.alert_thresholds,
            alert_group_overrides: settings.alert_group_overrides,
            alert_sound_settings: settings.alert_sound_settings,
            network_listen: settings.network_listen,
            osc_bridge: settings.osc_bridge,
            appearance_settings: settings.appearance_settings,
        })
    }

    /// Temp-file + rename (atomic on the same filesystem), rotating any
    /// existing file to `<name>.bak` first — same crash-safety rationale as
    /// `Project::save`. `Project`'s tables and this crate's own desktop
    /// tables are written in one transaction, so a crash mid-save can never
    /// leave the two halves out of sync with each other.
    pub fn save(&self, path: &Path) -> Result<(), ProjectError> {
        if path.exists() {
            fs::copy(path, backup_path(path))?;
        }
        let tmp = path.with_extension("mictrace.tmp");
        {
            let mut conn = Connection::open(&tmp)?;
            mictrace_core::project::ensure_schema(&conn)?;
            ensure_desktop_schema(&conn)?;
            let tx = conn.transaction()?;
            self.project.write_to(&tx)?;
            write_desktop_settings(self, &tx)?;
            tx.commit()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::project::ChannelEntry;

    /// The core of the bundle rule: whatever the operator typed becomes a
    /// folder, and the show file sits inside it under the same name.
    #[test]
    fn a_picked_name_becomes_a_folder_holding_the_show_file() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Tuesday Rehearsal.mictrace")),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            ))
        );
    }

    /// macOS may hand back the typed name with no extension at all — same
    /// bundle either way.
    #[test]
    fn a_name_without_an_extension_produces_the_same_bundle() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Tuesday Rehearsal")),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            ))
        );
    }

    /// Re-saving over an existing show must not nest a second bundle inside
    /// the first — that would orphan the `actors/` folder already sitting
    /// beside the original file.
    #[test]
    fn saving_into_an_existing_bundle_does_not_nest_another_one() {
        assert_eq!(
            bundle_show_path(Path::new(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            )),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            ))
        );
    }

    /// ...but a *differently* named show saved inside another show's folder
    /// still gets its own bundle — the no-nest rule keys on the names
    /// matching, not merely on being inside some folder.
    #[test]
    fn a_differently_named_show_still_gets_its_own_bundle() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Tuesday Rehearsal/Wednesday.mictrace")),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Wednesday/Wednesday.mictrace"
            ))
        );
    }

    /// Only a literal `.mictrace` extension is stripped: "Act 1.2" typed
    /// without one must not be truncated to "Act 1"
    /// ([`bundle_name`]'s doc comment).
    #[test]
    fn a_dotted_name_is_not_mistaken_for_an_extension() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Act 1.2")),
            Some(PathBuf::from("/shows/Act 1.2/Act 1.2.mictrace"))
        );
        assert_eq!(
            bundle_show_path(Path::new("/shows/Act 1.2.mictrace")),
            Some(PathBuf::from("/shows/Act 1.2/Act 1.2.mictrace"))
        );
    }

    #[test]
    fn auto_clear_text_saved_before_interference_pads_with_never() {
        assert_eq!(
            auto_clear_from_text("15,0,90,0,300"),
            [15, 0, 90, 0, 300, 0]
        );
        assert_eq!(auto_clear_from_text("1,2,3,4,5,6"), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn a_path_with_no_file_name_has_no_bundle() {
        assert_eq!(bundle_show_path(Path::new("/")), None);
    }

    /// The bundle is created with `actors/` already in it, so a saved show
    /// has the documented shape before any headshot is uploaded.
    #[test]
    fn creating_a_bundle_makes_the_actors_directory_too() {
        let root = temp_path("bundle-dirs");
        let show = bundle_show_path(&root.join("Tuesday Rehearsal")).expect("bundle path");

        create_bundle_dirs(&show).expect("create bundle");

        let dir = show.parent().expect("bundle dir");
        assert!(dir.is_dir(), "bundle folder must exist");
        assert!(dir.join("actors").is_dir(), "actors/ must exist");
        assert_eq!(
            show.file_name().and_then(|n| n.to_str()),
            Some("Tuesday Rehearsal.mictrace")
        );

        // Idempotent: re-saving over an existing show is not an error.
        create_bundle_dirs(&show).expect("second create");

        let _ = fs::remove_dir_all(&root);
    }

    /// A saved bundle holds its `.bak` inside the folder too, not loose
    /// beside it — the whole point is that the directory *is* the show.
    #[test]
    fn the_backup_rotates_inside_the_bundle() {
        let root = temp_path("bundle-bak");
        let show = bundle_show_path(&root.join("My Show")).expect("bundle path");
        create_bundle_dirs(&show).expect("create bundle");

        let file = ShowFile::default();
        file.save(&show).expect("first save");
        file.save(&show).expect("second save");

        let dir = show.parent().expect("bundle dir");
        assert!(dir.join("My Show.mictrace").is_file());
        assert!(dir.join("My Show.mictrace.bak").is_file());
        assert!(
            !root.join("My Show.mictrace.bak").exists(),
            "the .bak must not land outside the bundle"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Test isolation (`last_show_pointer_path`'s doc comment): the pointer
    /// a test reads/writes must live in the temp dir, never the developer's
    /// real home-directory one, or the suite's result depends on which show
    /// happened to be open last.
    #[test]
    fn the_last_show_pointer_is_isolated_from_the_real_one_in_tests() {
        let pointer = last_show_pointer_path();
        assert!(
            pointer.starts_with(std::env::temp_dir()),
            "test pointer escaped the temp dir: {}",
            pointer.display()
        );
        if let Some(home) = std::env::home_dir() {
            assert!(
                !pointer.starts_with(home.join(".mictrace")),
                "test pointer must never be the real one"
            );
        }
    }

    /// [`insert_recent`]'s core rule: a fresh path lands first.
    #[test]
    fn inserting_a_new_path_puts_it_first() {
        let existing = vec![PathBuf::from("/shows/a.mictrace")];
        let result = insert_recent(&existing, Path::new("/shows/b.mictrace"));
        assert_eq!(
            result,
            vec![
                PathBuf::from("/shows/b.mictrace"),
                PathBuf::from("/shows/a.mictrace"),
            ]
        );
    }

    /// Re-opening a show already in the list moves it to the front instead
    /// of appearing twice.
    #[test]
    fn inserting_an_existing_path_moves_it_to_front_without_duplicating() {
        let existing = vec![
            PathBuf::from("/shows/a.mictrace"),
            PathBuf::from("/shows/b.mictrace"),
        ];
        let result = insert_recent(&existing, Path::new("/shows/b.mictrace"));
        assert_eq!(
            result,
            vec![
                PathBuf::from("/shows/b.mictrace"),
                PathBuf::from("/shows/a.mictrace"),
            ]
        );
    }

    /// The list never grows past [`MAX_RECENT_SHOWS`] — the oldest entry
    /// falls off the end.
    #[test]
    fn the_recent_list_caps_at_the_maximum() {
        let existing: Vec<PathBuf> = (0..MAX_RECENT_SHOWS)
            .map(|i| PathBuf::from(format!("/shows/{i}.mictrace")))
            .collect();
        let result = insert_recent(&existing, Path::new("/shows/new.mictrace"));
        assert_eq!(result.len(), MAX_RECENT_SHOWS);
        assert_eq!(result[0], PathBuf::from("/shows/new.mictrace"));
        assert!(
            !result.contains(&PathBuf::from(format!(
                "/shows/{}.mictrace",
                MAX_RECENT_SHOWS - 1
            ))),
            "the oldest entry must have fallen off the cap"
        );
    }

    #[test]
    fn recent_show_paths_is_empty_when_no_pointer_file_exists() {
        let pointer = temp_path("recents-missing");
        assert_eq!(recent_show_paths_at(&pointer), Vec::<PathBuf>::new());
    }

    /// Full round trip through the pointer file itself (not just the pure
    /// `insert_recent` logic above), isolated to a per-test path so this
    /// can safely run concurrently with every other test in this binary.
    #[test]
    fn remembering_paths_round_trips_through_the_pointer_file_mru_first() {
        let pointer = temp_path("recents-round-trip");
        remember_recent_show_path_at(&pointer, Path::new("/shows/one.mictrace"));
        remember_recent_show_path_at(&pointer, Path::new("/shows/two.mictrace"));
        remember_recent_show_path_at(&pointer, Path::new("/shows/one.mictrace"));

        assert_eq!(
            recent_show_paths_at(&pointer),
            vec![
                PathBuf::from("/shows/one.mictrace"),
                PathBuf::from("/shows/two.mictrace"),
            ]
        );
        let _ = fs::remove_file(&pointer);
    }

    /// The `cfg(test)` pointer must live in the temp dir, never the
    /// developer's real `~/.mictrace/`, same reasoning as
    /// [`the_last_show_pointer_is_isolated_from_the_real_one_in_tests`].
    #[test]
    fn the_recent_shows_pointer_is_isolated_from_the_real_one_in_tests() {
        let pointer = recent_shows_pointer_path();
        assert!(
            pointer.starts_with(std::env::temp_dir()),
            "test pointer escaped the temp dir: {}",
            pointer.display()
        );
        if let Some(home) = std::env::home_dir() {
            assert!(
                !pointer.starts_with(home.join(".mictrace")),
                "test pointer must never be the real one"
            );
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "mictrace-show-file-test-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn save_then_load_round_trips_project_and_desktop_settings() {
        let path = temp_path("round-trip.mictrace");
        let mut show = ShowFile::default();
        show.project.patch.set(1, 1);
        show.project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        });
        show.audio_settings.input_device = Some("Scarlett 18i20".into());
        show.alert_thresholds.fd_score = 42;
        show.alert_group_overrides.insert(
            0,
            AlertThresholds {
                fd_score: 80,
                ..AlertThresholds::default()
            },
        );
        show.alert_sound_settings.peak = crate::alerts_panel::SoundLevel::Off;
        show.alert_sound_settings.auto_clear_s = [15, 0, 90, 0, 300, 45];
        show.alert_sound_settings.interference = crate::alerts_panel::SoundLevel::Soft;
        show.network_listen.all_interfaces = false;
        show.network_listen.selected = vec!["192.168.1.5".parse().unwrap()];
        show.osc_bridge.enabled = true;
        show.osc_bridge.port = 48622;
        show.osc_bridge.allowlist = vec!["10.0.0.5".parse().unwrap()];
        show.osc_bridge.alert_targets = vec!["10.0.0.9:9000".parse().unwrap()];
        show.appearance_settings.photo_style = crate::card_photo::PhotoStyle::FullBleed;
        show.appearance_settings.photo_opacity = 0.75;

        show.save(&path).expect("save");
        let loaded = ShowFile::load(&path).expect("load");
        assert_eq!(show, loaded);
        let _ = fs::remove_file(&path);
    }
}
