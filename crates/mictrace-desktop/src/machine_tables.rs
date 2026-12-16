//! The desktop's machine-level settings sections (spec/01 §Configuration &
//! persistence): audio device/buffer/startup, "Listen on" interfaces, the OSC
//! bridge, appearance, and alert view settings (per-kind enabled, sound,
//! auto-clear; 04 §4.3).
//!
//! They live in `settings.db` under the `"desktop"` schema owner. Show files
//! written before rev. 2026-12-11 carry the same sections in tables of the
//! same names and shapes, so every read here works against either database:
//! `settings.db` for normal use, an old show file for the one-time import
//! ([`import_absent`]). Writes only ever go to `settings.db`.
//!
//! Each section is a single `id = 0` row (plus ordered child rows for the
//! address lists). "No row" means "never set on this machine", which is
//! different from "set to the defaults": only an absent section accepts an
//! import from an old show.

use std::net::{IpAddr, SocketAddr};

use mictrace_core::machine_settings::MachineSettings;
use rusqlite::{params, Connection, OptionalExtension};

use crate::alerts_panel::{AlertSoundSettings, SoundLevel, ALERT_KIND_COUNT};
use crate::card_photo::{AppearanceSettings, CardLabel, PhotoStyle};
use crate::channel_card::CardZoom;
use crate::network_settings::{ListenSettings, OscBridgeSettings};
use crate::settings::AudioSettings;

/// The schema owner name these tables are versioned under in `settings.db`.
pub const OWNER: &str = "desktop";

/// Append-only (`MachineSettings::ensure_schema`). Same table names and
/// shapes as the pre-2026-12-11 show file's, except that `audio_settings`
/// has no `active_input_channels`: card count is show data.
pub const MIGRATIONS: &[&str] = &[
    // v1
    "CREATE TABLE audio_settings (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         input_device TEXT,
         output_device TEXT,
         buffer_frames INTEGER,
         start_audio_on_launch INTEGER NOT NULL DEFAULT 0
     );
     CREATE TABLE alert_sound_settings (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         peak TEXT NOT NULL,
         fd TEXT NOT NULL,
         silence TEXT NOT NULL,
         battery TEXT NOT NULL,
         rf TEXT NOT NULL,
         interference TEXT NOT NULL,
         disabled_mask INTEGER NOT NULL,
         auto_clear_s TEXT NOT NULL
     );
     CREATE TABLE network_listen (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         all_interfaces INTEGER NOT NULL
     );
     CREATE TABLE network_listen_addrs (
         position INTEGER PRIMARY KEY,
         addr TEXT NOT NULL
     );
     CREATE TABLE osc_bridge (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         enabled INTEGER NOT NULL,
         port INTEGER NOT NULL
     );
     CREATE TABLE osc_bridge_allowlist (
         position INTEGER PRIMARY KEY,
         addr TEXT NOT NULL
     );
     CREATE TABLE osc_bridge_alert_targets (
         position INTEGER PRIMARY KEY,
         target TEXT NOT NULL
     );
     CREATE TABLE appearance_settings (
         id INTEGER PRIMARY KEY CHECK (id = 0),
         photo_style TEXT NOT NULL,
         photo_opacity REAL NOT NULL,
         card_label TEXT NOT NULL,
         card_zoom TEXT NOT NULL
     );",
    // v2: the new-show starting point (`starting_point.rs`).
    crate::starting_point::MIGRATION,
];

/// Every machine-level section, each `None` when it has no row. Loading
/// `settings.db` gives what this machine has saved; loading an old show file
/// gives what it carried, for [`import_absent`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MachinePrefs {
    /// `active_input_channels` (card count) is always `None` here: it's
    /// show data.
    pub audio: Option<AudioSettings>,
    pub alerts: Option<AlertSoundSettings>,
    pub listen: Option<ListenSettings>,
    pub osc: Option<OscBridgeSettings>,
    pub appearance: Option<AppearanceSettings>,
}

impl MachinePrefs {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn read(conn: &Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            audio: read_audio(conn)?,
            alerts: read_alerts(conn)?,
            listen: read_listen(conn)?,
            osc: read_osc(conn)?,
            appearance: read_appearance(conn)?,
        })
    }

    /// Writes every `Some` section; leaves `None` ones as they are.
    pub fn write(&self, conn: &Connection) -> rusqlite::Result<()> {
        if let Some(audio) = &self.audio {
            write_audio(conn, audio)?;
        }
        if let Some(alerts) = &self.alerts {
            write_alerts(conn, alerts)?;
        }
        if let Some(listen) = &self.listen {
            write_listen(conn, listen)?;
        }
        if let Some(osc) = &self.osc {
            write_osc(conn, osc)?;
        }
        if let Some(appearance) = &self.appearance {
            write_appearance(conn, appearance)?;
        }
        Ok(())
    }
}

/// Registers the desktop's tables in `store`.
pub fn ensure_schema(store: &MachineSettings) {
    if let Err(err) = store.ensure_schema(OWNER, MIGRATIONS) {
        tracing::warn!(error = %err, "desktop machine settings schema failed; settings won't persist");
    }
}

/// What this machine has saved. A read failure is logged and treated as
/// "nothing saved", so the app runs on defaults.
pub fn load(store: &MachineSettings) -> MachinePrefs {
    store
        .with_conn(|conn| MachinePrefs::read(conn))
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not read machine settings; using defaults");
            MachinePrefs::default()
        })
}

/// Saves the `Some` sections of `prefs` in one transaction. Best-effort.
pub fn save(store: &MachineSettings, prefs: &MachinePrefs) {
    let result = store.with_conn(|conn| {
        let tx = conn.transaction()?;
        prefs.write(&tx)?;
        tx.commit()
    });
    if let Err(err) = result {
        tracing::warn!(error = %err, "could not save machine settings");
    }
}

/// The one-time import from an old show file (spec/05 §5.13): each section
/// `legacy` carries is saved only if this machine has nothing for it yet, so
/// an upgrade keeps an operator's setup and a show never overwrites a
/// machine's own settings. The audio **device** names are never imported
/// (they don't line up between machines); the rest of the audio section
/// (buffer size, start on launch) is.
///
/// `source` names where `legacy` came from, for the log. Returns the
/// sections actually imported, for the caller to apply to live state.
pub fn import_absent(store: &MachineSettings, legacy: &MachinePrefs, source: &str) -> MachinePrefs {
    if legacy.is_empty() {
        return MachinePrefs::default();
    }
    let have = load(store);
    let imported = MachinePrefs {
        audio: if have.audio.is_none() {
            legacy.audio.as_ref().map(|a| AudioSettings {
                input_device: None,
                output_device: None,
                active_input_channels: None,
                ..a.clone()
            })
        } else {
            None
        },
        alerts: if have.alerts.is_none() {
            legacy.alerts
        } else {
            None
        },
        listen: if have.listen.is_none() {
            legacy.listen.clone()
        } else {
            None
        },
        osc: if have.osc.is_none() {
            legacy.osc.clone()
        } else {
            None
        },
        appearance: if have.appearance.is_none() {
            legacy.appearance
        } else {
            None
        },
    };
    if !imported.is_empty() {
        save(store, &imported);
        tracing::info!(?imported, source, "imported machine settings");
    }
    imported
}

// --- Sections ----------------------------------------------------------------

fn read_audio(conn: &Connection) -> rusqlite::Result<Option<AudioSettings>> {
    conn.query_row(
        "SELECT input_device, output_device, buffer_frames, start_audio_on_launch
         FROM audio_settings WHERE id = 0",
        [],
        |row| {
            Ok(AudioSettings {
                input_device: row.get(0)?,
                output_device: row.get(1)?,
                buffer_frames: row.get::<_, Option<i64>>(2)?.map(|v| v as u32),
                active_input_channels: None,
                start_audio_on_launch: row.get(3)?,
            })
        },
    )
    .optional()
}

fn write_audio(conn: &Connection, audio: &AudioSettings) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO audio_settings
             (id, input_device, output_device, buffer_frames, start_audio_on_launch)
         VALUES (0, ?1, ?2, ?3, ?4)",
        params![
            audio.input_device,
            audio.output_device,
            audio.buffer_frames.map(i64::from),
            audio.start_audio_on_launch,
        ],
    )?;
    Ok(())
}

fn read_alerts(conn: &Connection) -> rusqlite::Result<Option<AlertSoundSettings>> {
    let row = conn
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
    let Some((peak, fd, silence, battery, rf, disabled_mask, auto_clear, interference)) = row
    else {
        return Ok(None);
    };
    Ok(Some(AlertSoundSettings {
        peak: sound_level_from_text(&peak)?,
        fd: sound_level_from_text(&fd)?,
        silence: sound_level_from_text(&silence)?,
        battery: sound_level_from_text(&battery)?,
        rf: sound_level_from_text(&rf)?,
        interference: sound_level_from_text(&interference)?,
        disabled_mask,
        auto_clear_s: auto_clear_from_text(&auto_clear),
    }))
}

fn write_alerts(conn: &Connection, alerts: &AlertSoundSettings) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO alert_sound_settings
             (id, peak, fd, silence, battery, rf, disabled_mask, auto_clear_s, interference)
         VALUES (0, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            sound_level_text(alerts.peak),
            sound_level_text(alerts.fd),
            sound_level_text(alerts.silence),
            sound_level_text(alerts.battery),
            sound_level_text(alerts.rf),
            alerts.disabled_mask,
            auto_clear_to_text(alerts.auto_clear_s),
            sound_level_text(alerts.interference),
        ],
    )?;
    Ok(())
}

fn read_listen(conn: &Connection) -> rusqlite::Result<Option<ListenSettings>> {
    let Some(all_interfaces) = conn
        .query_row(
            "SELECT all_interfaces FROM network_listen WHERE id = 0",
            [],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(ListenSettings {
        all_interfaces,
        selected: read_parsed_list(
            conn,
            "SELECT addr FROM network_listen_addrs ORDER BY position",
        )?,
    }))
}

fn write_listen(conn: &Connection, listen: &ListenSettings) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO network_listen (id, all_interfaces) VALUES (0, ?1)",
        params![listen.all_interfaces],
    )?;
    write_list(conn, "network_listen_addrs", "addr", &listen.selected)
}

fn read_osc(conn: &Connection) -> rusqlite::Result<Option<OscBridgeSettings>> {
    let Some((enabled, port)) = conn
        .query_row(
            "SELECT enabled, port FROM osc_bridge WHERE id = 0",
            [],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(OscBridgeSettings {
        enabled,
        port: port as u16,
        allowlist: read_parsed_list::<IpAddr>(
            conn,
            "SELECT addr FROM osc_bridge_allowlist ORDER BY position",
        )?,
        alert_targets: read_parsed_list::<SocketAddr>(
            conn,
            "SELECT target FROM osc_bridge_alert_targets ORDER BY position",
        )?,
    }))
}

fn write_osc(conn: &Connection, osc: &OscBridgeSettings) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO osc_bridge (id, enabled, port) VALUES (0, ?1, ?2)",
        params![osc.enabled, i64::from(osc.port)],
    )?;
    write_list(conn, "osc_bridge_allowlist", "addr", &osc.allowlist)?;
    write_list(
        conn,
        "osc_bridge_alert_targets",
        "target",
        &osc.alert_targets,
    )
}

fn read_appearance(conn: &Connection) -> rusqlite::Result<Option<AppearanceSettings>> {
    let row = conn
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
    let Some((photo_style, photo_opacity, card_label, card_zoom)) = row else {
        return Ok(None);
    };
    Ok(Some(AppearanceSettings {
        photo_style: photo_style_from_text(&photo_style)?,
        photo_opacity: photo_opacity as f32,
        card_label: card_label_from_text(&card_label)?,
        card_zoom: card_zoom_from_text(&card_zoom)?,
    }))
}

fn write_appearance(conn: &Connection, appearance: &AppearanceSettings) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO appearance_settings
             (id, photo_style, photo_opacity, card_label, card_zoom)
         VALUES (0, ?1, ?2, ?3, ?4)",
        params![
            photo_style_text(appearance.photo_style),
            f64::from(appearance.photo_opacity),
            card_label_text(appearance.card_label),
            card_zoom_text(appearance.card_zoom),
        ],
    )?;
    Ok(())
}

/// `table`'s rows, replaced by `items` in order. `table`/`column` are
/// compile-time constants from this module, never user input.
fn write_list<T: ToString>(
    conn: &Connection,
    table: &str,
    column: &str,
    items: &[T],
) -> rusqlite::Result<()> {
    conn.execute(&format!("DELETE FROM {table}"), [])?;
    let sql = format!("INSERT INTO {table} (position, {column}) VALUES (?1, ?2)");
    for (position, item) in items.iter().enumerate() {
        conn.execute(&sql, params![position as i64, item.to_string()])?;
    }
    Ok(())
}

fn read_parsed_list<T: std::str::FromStr>(
    conn: &Connection,
    sql: &str,
) -> rusqlite::Result<Vec<T>> {
    let mut stmt = conn.prepare(sql)?;
    let texts = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    texts
        .into_iter()
        .map(|text| {
            text.parse().map_err(|_| {
                rusqlite::Error::InvalidColumnType(0, text, rusqlite::types::Type::Text)
            })
        })
        .collect()
}

// --- Text codecs ---------------------------------------------------------------

/// `auto_clear_s` as stored: comma-separated seconds in `AlertKind` index
/// order. Malformed or missing entries (a row saved before a kind existed)
/// read as 0 (never) rather than failing the whole load.
pub(crate) fn auto_clear_to_text(v: [u16; ALERT_KIND_COUNT]) -> String {
    v.iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn auto_clear_from_text(text: &str) -> [u16; ALERT_KIND_COUNT] {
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
        format!("unknown {context}: {value}").into(),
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
    match s {
        "Off" => Ok(SoundLevel::Off),
        "Soft" => Ok(SoundLevel::Soft),
        "Loud" => Ok(SoundLevel::Loud),
        other => Err(unknown_variant("sound level", other)),
    }
}

fn photo_style_text(style: PhotoStyle) -> &'static str {
    match style {
        PhotoStyle::Thumbnail => "Thumbnail",
        PhotoStyle::FullBleed => "FullBleed",
    }
}

fn photo_style_from_text(s: &str) -> rusqlite::Result<PhotoStyle> {
    match s {
        "Thumbnail" => Ok(PhotoStyle::Thumbnail),
        "FullBleed" => Ok(PhotoStyle::FullBleed),
        other => Err(unknown_variant("photo style", other)),
    }
}

fn card_label_text(label: CardLabel) -> &'static str {
    match label {
        CardLabel::ActorName => "ActorName",
        CardLabel::ActorRole => "ActorRole",
    }
}

fn card_label_from_text(s: &str) -> rusqlite::Result<CardLabel> {
    match s {
        "ActorName" => Ok(CardLabel::ActorName),
        "ActorRole" => Ok(CardLabel::ActorRole),
        other => Err(unknown_variant("card label", other)),
    }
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
    match s {
        "Micro" => Ok(CardZoom::Micro),
        "Small" => Ok(CardZoom::Small),
        "Normal" => Ok(CardZoom::Normal),
        "Large" => Ok(CardZoom::Large),
        other => Err(unknown_variant("card zoom", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::alerts::AlertKind;

    fn store() -> MachineSettings {
        let store = MachineSettings::in_memory();
        ensure_schema(&store);
        store
    }

    fn every_section_changed() -> MachinePrefs {
        let mut alerts = AlertSoundSettings {
            peak: SoundLevel::Off,
            interference: SoundLevel::Soft,
            auto_clear_s: [15, 0, 90, 0, 300, 45],
            ..AlertSoundSettings::default()
        };
        alerts.set_enabled_for(AlertKind::Silence, false);
        MachinePrefs {
            audio: Some(AudioSettings {
                input_device: Some("Dante Virtual Soundcard".into()),
                output_device: Some("MacBook Pro Speakers".into()),
                buffer_frames: Some(128),
                active_input_channels: None,
                start_audio_on_launch: true,
            }),
            alerts: Some(alerts),
            listen: Some(ListenSettings {
                all_interfaces: false,
                selected: vec!["192.168.1.5".parse().unwrap()],
            }),
            osc: Some(OscBridgeSettings {
                enabled: true,
                port: 48622,
                allowlist: vec!["10.0.0.5".parse().unwrap()],
                alert_targets: vec!["10.0.0.9:9000".parse().unwrap()],
            }),
            appearance: Some(AppearanceSettings {
                photo_style: PhotoStyle::FullBleed,
                photo_opacity: 0.75,
                card_label: CardLabel::ActorRole,
                card_zoom: CardZoom::Large,
            }),
        }
    }

    #[test]
    fn a_fresh_machine_has_no_sections() {
        assert!(load(&store()).is_empty());
    }

    #[test]
    fn every_section_round_trips() {
        let store = store();
        let prefs = every_section_changed();
        save(&store, &prefs);
        assert_eq!(load(&store), prefs);
    }

    #[test]
    fn saving_one_section_leaves_the_others_absent() {
        let store = store();
        save(
            &store,
            &MachinePrefs {
                appearance: every_section_changed().appearance,
                ..MachinePrefs::default()
            },
        );
        let loaded = load(&store);
        assert!(loaded.appearance.is_some());
        assert!(loaded.audio.is_none() && loaded.alerts.is_none() && loaded.osc.is_none());
    }

    #[test]
    fn import_fills_only_absent_sections_and_never_takes_the_device() {
        let store = store();
        let mine = AppearanceSettings {
            photo_opacity: 0.3,
            ..AppearanceSettings::default()
        };
        save(
            &store,
            &MachinePrefs {
                appearance: Some(mine),
                ..MachinePrefs::default()
            },
        );
        let legacy = every_section_changed();

        let imported = import_absent(&store, &legacy, "test");

        assert_eq!(imported.appearance, None, "this machine's own value wins");
        let audio = imported.audio.expect("buffer/startup import");
        assert_eq!((audio.input_device, audio.output_device), (None, None));
        assert_eq!(audio.buffer_frames, Some(128));
        assert!(audio.start_audio_on_launch);
        let loaded = load(&store);
        assert_eq!(loaded.appearance, Some(mine));
        assert_eq!(loaded.alerts, legacy.alerts);
        assert_eq!(loaded.osc, legacy.osc);
        assert_eq!(loaded.audio.and_then(|a| a.input_device), None);

        // A second old show imports nothing: every section is present now.
        assert!(import_absent(&store, &legacy, "test").is_empty());
    }

    #[test]
    fn auto_clear_text_saved_before_interference_pads_with_never() {
        assert_eq!(
            auto_clear_from_text("15,0,90,0,300"),
            [15, 0, 90, 0, 300, 0]
        );
        assert_eq!(auto_clear_from_text("1,2,3,4,5,6"), [1, 2, 3, 4, 5, 6]);
    }
}
