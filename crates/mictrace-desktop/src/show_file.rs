//! "Show file" persistence (pulled forward from its later-milestone home —
//! see `TODO.md`'s cross-cutting entry — because testing needs channel
//! names/patch/settings to survive an app restart well before M4/M5 land).
//!
//! Wraps `mictrace_core::project::Project` (channel names, patch, marked
//! events — already spec'd and persisted per spec/04 §4.6) together with the
//! the desktop-only show settings: card count and alert thresholds/group
//! overrides. Machine-level settings (audio device, network, appearance,
//! alert sounds) are not show data and live in `settings.db` instead
//! (spec/01 §Configuration & persistence; `machine_tables`). These are
//! desktop UI state, not core domain state, so they can't live on
//! `Project` itself without violating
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

use crate::machine_tables::MachinePrefs;
use mictrace_core::machine_settings::MachineSettings;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShowFile {
    #[serde(flatten)]
    pub project: Project,
    /// Settings→Audio's card count (spec/05 §5.9): how many channel cards
    /// the grid shows. Show data, unlike the rest of the Audio section,
    /// which is machine settings (spec/01). `None` = one per input.
    #[serde(default)]
    pub card_count: Option<u16>,
    #[serde(default)]
    pub alert_thresholds: AlertThresholds,
    /// Settings→Alerts' per-group override matrix (spec/05 §5.9, spec/04
    /// §4.1's group leg) — absent groups use `alert_thresholds`. Keyed by
    /// `GroupId`; an entry whose group no longer exists is harmless (the
    /// resolver only ever looks up live group ids) but the app prunes on
    /// group removal anyway.
    #[serde(default)]
    pub alert_group_overrides: HashMap<GroupId, AlertThresholds>,
    /// The machine-level sections a show file written before rev.
    /// 2026-12-11 carried (audio device/buffer, listen interfaces, OSC
    /// bridge, appearance, alert view settings), read on load for the
    /// one-time import into machine settings (`machine_tables::
    /// import_absent`). Never written: a show saved now has none, so this
    /// is empty for it.
    #[serde(skip)]
    pub legacy_machine: MachinePrefs,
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

/// The desktop's own show-file tables. Only `card_layout`,
/// `alert_thresholds` and `alert_group_overrides` are still written; the
/// rest are the machine-level sections show files carried before rev.
/// 2026-12-11, kept here (and migrated below) so an old file still reads for
/// the one-time import. A show saved now leaves them empty.
const DESKTOP_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS card_layout (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    active_input_channels INTEGER
);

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
        "INSERT OR REPLACE INTO card_layout (id, active_input_channels) VALUES (0, ?1)",
        params![show.card_count.map(i64::from)],
    )?;

    write_alert_thresholds_singleton(conn, &show.alert_thresholds)?;

    conn.execute("DELETE FROM alert_group_overrides", [])?;
    for (group_id, thresholds) in &show.alert_group_overrides {
        write_alert_group_override(conn, *group_id, thresholds)?;
    }
    Ok(())
}

fn read_desktop_settings(conn: &Connection) -> rusqlite::Result<ShowFileSettings> {
    // Card count: its own table now; a show saved before rev. 2026-12-11
    // kept it in the (otherwise machine-level) `audio_settings` row.
    let card_count = match conn
        .query_row(
            "SELECT active_input_channels FROM card_layout WHERE id = 0",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
    {
        Some(count) => count,
        None => conn
            .query_row(
                "SELECT active_input_channels FROM audio_settings WHERE id = 0",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten(),
    }
    .map(|v| v as u16);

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

    Ok(ShowFileSettings {
        card_count,
        alert_thresholds,
        alert_group_overrides,
        legacy_machine: MachinePrefs::read(conn)?,
    })
}

struct ShowFileSettings {
    card_count: Option<u16>,
    alert_thresholds: AlertThresholds,
    alert_group_overrides: HashMap<GroupId, AlertThresholds>,
    legacy_machine: MachinePrefs,
}

/// Records `path` as this machine's most recently saved or opened show:
/// reopened silently at the next launch, and first in the setup wizard's
/// Load list (spec/05 §5.13). Called after every successful Save/Save
/// As/Open. Lives in machine settings (spec/01), not the show file.
/// Best-effort: a failed write means the next launch won't auto-reopen, not
/// a user-facing error.
pub fn remember_show(store: &MachineSettings, path: &Path) {
    if let Err(err) = store.remember_show(path) {
        tracing::warn!(error = %err, path = %path.display(), "could not record recent show");
    }
}

/// The show to silently reopen at launch, if any. A pointer to a
/// since-deleted show isn't filtered here; the caller's load just fails and
/// it starts fresh, which is never an error.
pub fn last_show_path(store: &MachineSettings) -> Option<PathBuf> {
    store.last_show().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "could not read the last show");
        None
    })
}

/// Recent shows, most recently used first, for the setup wizard's Load
/// screen (spec/05 §5.13, TODO X.48). Doesn't filter out missing files: the
/// Load screen tries each one and skips the ones that are gone or corrupt.
pub fn recent_show_paths(store: &MachineSettings) -> Vec<PathBuf> {
    store.recent_shows().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "could not read recent shows");
        Vec::new()
    })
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
            card_count: settings.card_count,
            alert_thresholds: settings.alert_thresholds,
            alert_group_overrides: settings.alert_group_overrides,
            legacy_machine: settings.legacy_machine,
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
        show.card_count = Some(24);
        show.alert_thresholds.fd_score = 42;
        show.alert_group_overrides.insert(
            0,
            AlertThresholds {
                fd_score: 80,
                ..AlertThresholds::default()
            },
        );

        show.save(&path).expect("save");
        let loaded = ShowFile::load(&path).expect("load");
        assert_eq!(show, loaded);
        assert!(
            loaded.legacy_machine.is_empty(),
            "a show saved now carries no machine settings"
        );
        let _ = fs::remove_file(&path);
    }

    /// A show saved before rev. 2026-12-11: machine-level rows beside the
    /// show data, and the card count inside `audio_settings`. Loading
    /// surfaces them for the import; saving it again drops them.
    #[test]
    fn an_old_shows_machine_sections_are_read_for_import_then_dropped_on_save() {
        let path = temp_path("legacy.mictrace");
        ShowFile::default().save(&path).expect("seed");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DELETE FROM card_layout;
                 INSERT INTO audio_settings
                     (id, input_device, output_device, buffer_frames, active_input_channels,
                      start_audio_on_launch)
                     VALUES (0, 'Scarlett 18i20', NULL, 256, 16, 1);
                 INSERT INTO appearance_settings
                     (id, photo_style, photo_opacity, card_label, card_zoom)
                     VALUES (0, 'FullBleed', 0.5, 'ActorRole', 'Small');
                 INSERT INTO alert_sound_settings
                     (id, peak, fd, silence, battery, rf, disabled_mask, auto_clear_s)
                     VALUES (0, 'Off', 'Loud', 'Soft', 'Off', 'Off', 0, '15,0,90,0,300');",
            )
            .unwrap();
        }

        let loaded = ShowFile::load(&path).expect("load");
        assert_eq!(
            loaded.card_count,
            Some(16),
            "card count is show data, read from the old row"
        );
        let audio = loaded
            .legacy_machine
            .audio
            .clone()
            .expect("legacy audio row");
        assert_eq!(audio.input_device.as_deref(), Some("Scarlett 18i20"));
        assert_eq!(audio.buffer_frames, Some(256));
        assert_eq!(
            loaded.legacy_machine.appearance.map(|a| a.card_zoom),
            Some(crate::channel_card::CardZoom::Small)
        );
        assert_eq!(
            loaded.legacy_machine.alerts.map(|a| a.auto_clear_s),
            Some([15, 0, 90, 0, 300, 0])
        );
        assert!(
            loaded.legacy_machine.listen.is_none(),
            "absent rows stay absent"
        );

        loaded.save(&path).expect("resave");
        let resaved = ShowFile::load(&path).expect("reload");
        assert_eq!(resaved.card_count, Some(16));
        assert!(resaved.legacy_machine.is_empty());
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }
}
