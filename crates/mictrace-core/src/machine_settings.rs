//! Per-machine settings store, `settings.db` (spec/01 §Configuration &
//! persistence, rev. 2026-12-11): everything tied to *this* computer or to the
//! person sitting at it, as opposed to the show file, which travels with the
//! show. The test for which store a value belongs in is "if this show folder
//! were copied to a different computer, should the value travel with it?".
//!
//! This module owns the database itself, not most of what's in it:
//!
//! - **Location**: [`default_path`], the platform's per-user, per-machine
//!   app-data dir (`data_local_dir`, so Local rather than Roaming on Windows:
//!   audio device names must not follow a roaming profile to another PC).
//! - **Opening**: WAL plus a busy timeout, so a server and a client running on
//!   one machine (common in testing) can share it. A file that can't be
//!   opened or fails `quick_check` is renamed aside and replaced with an empty
//!   one; a directory that can't be created falls back to an in-memory store.
//!   Losing settings is recoverable (defaults come back), so this is never a
//!   hard error.
//! - **Schema versions per owner**: each crate that keeps tables here (the
//!   desktop app's settings, `mictrace-server::net`'s pairing/TOFU tables)
//!   registers an ordered migration list under its own name with
//!   [`MachineSettings::ensure_schema`]. One `PRAGMA user_version` can't
//!   version several independently-evolving owners, so versions live in a
//!   `schema_versions` table instead.
//!
//! The one section core owns itself is the recent-shows list (whose head is
//! the show to silently reopen at launch), since "show" is a core concept.
//!
//! Writes go through immediately; nothing here is debounced or batched. None
//! of it runs on an audio thread: it's called from the UI and network
//! threads, where a tiny SQLite write is fine.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

/// File name inside [`default_path`]'s directory.
pub const FILE_NAME: &str = "settings.db";

/// How many shows [`MachineSettings::recent_shows`] keeps: enough for "the
/// last few productions on this machine" without the setup wizard's Load
/// screen list scrolling off a 760 px-tall window.
pub const MAX_RECENT_SHOWS: usize = 8;

/// How long a write waits for another process (a second instance on the
/// same machine) to release its lock before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// The owner name core's own tables are versioned under.
const CORE_OWNER: &str = "core";

const CORE_MIGRATIONS: &[&str] = &[
    // v1: recent shows, most-recently-used first (position 0 = the show to
    // reopen at launch).
    "CREATE TABLE recent_shows (
         position INTEGER PRIMARY KEY,
         path TEXT NOT NULL UNIQUE
     );",
];

#[derive(Debug, thiserror::Error)]
pub enum MachineSettingsError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, MachineSettingsError>;

/// `<data_local_dir>/settings.db`, e.g. `~/Library/Application
/// Support/org.mictrace.mictrace/settings.db` on macOS. `None` if the
/// platform dir can't be resolved (no home directory). Hosts that know their
/// own location (the iOS app container) pass a path to
/// [`MachineSettings::open`] instead.
pub fn default_path() -> Option<PathBuf> {
    default_dir().map(|dir| dir.join(FILE_NAME))
}

/// The directory [`default_path`] lives in. TLS identity keys sit beside
/// `settings.db` here (spec/01), as separate `0600` files rather than rows.
pub fn default_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("org", "mictrace", "mictrace")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
}

/// A shared handle to `settings.db`. Cheap to clone; every clone talks to the
/// same connection.
#[derive(Clone)]
pub struct MachineSettings {
    conn: Arc<Mutex<Connection>>,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for MachineSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineSettings")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl MachineSettings {
    /// Opens the store at [`default_path`]. Never fails: anything that stops
    /// the on-disk store from opening is logged and an in-memory store is
    /// returned, so the app runs on defaults rather than refusing to start.
    pub fn open_default() -> Self {
        match default_path() {
            Some(path) => Self::open_or_memory(&path),
            None => {
                tracing::warn!("no per-user app-data directory; machine settings won't persist");
                Self::in_memory()
            }
        }
    }

    /// [`open`](Self::open), falling back to [`in_memory`](Self::in_memory)
    /// with a warning.
    pub fn open_or_memory(path: &Path) -> Self {
        match Self::open(path) {
            Ok(store) => store,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "can't open machine settings; they won't persist this session");
                Self::in_memory()
            }
        }
    }

    /// Opens (creating if needed) the store at `path`. A file that isn't a
    /// readable SQLite database is renamed to `settings.db.corrupt-<unix
    /// time>` and replaced with an empty store; only failing to create or
    /// open the replacement is an error.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = match open_checked(path) {
            Ok(conn) => conn,
            Err(err) if path.exists() => {
                let aside = corrupt_path(path);
                tracing::warn!(path = %path.display(), moved_to = %aside.display(), error = %err, "machine settings unreadable; starting from defaults");
                std::fs::rename(path, &aside)?;
                // A WAL/SHM pair belonging to the bad file must not be
                // replayed into the fresh one.
                for suffix in ["-wal", "-shm"] {
                    let _ = std::fs::remove_file(sidecar(path, suffix));
                }
                open_checked(path)?
            }
            Err(err) => return Err(err),
        };
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Some(path.to_path_buf()),
        };
        store.ensure_schema(CORE_OWNER, CORE_MIGRATIONS)?;
        Ok(store)
    }

    /// A store that lives only as long as this handle (and its clones). For
    /// tests, and as the fallback when nothing can be opened on disk.
    pub fn in_memory() -> Self {
        // An in-memory open only fails on allocation failure; if even that
        // fails there's no store to fall back to.
        #[allow(clippy::expect_used)]
        let conn = Connection::open_in_memory().expect("in-memory SQLite");
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            path: None,
        };
        if let Err(err) = store.ensure_schema(CORE_OWNER, CORE_MIGRATIONS) {
            tracing::warn!(error = %err, "in-memory machine settings schema failed");
        }
        store
    }

    /// The on-disk path, or `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Brings `owner`'s tables up to date: runs `migrations[v..]`, where `v`
    /// is how many of them this database has already applied, all in one
    /// transaction. Migrations are append-only: never edit or reorder one
    /// that has shipped.
    ///
    /// A database already *ahead* of `migrations` (written by a newer build)
    /// is left untouched and logged. The owner's queries still run against
    /// it, which works as long as later migrations only add things.
    pub fn ensure_schema(&self, owner: &str, migrations: &[&str]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_versions (
                 owner TEXT PRIMARY KEY,
                 version INTEGER NOT NULL
             );",
        )?;
        let applied: usize = tx
            .query_row(
                "SELECT version FROM schema_versions WHERE owner = ?1",
                [owner],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map_or(0, |v| usize::try_from(v).unwrap_or(0));
        if applied > migrations.len() {
            tracing::warn!(
                owner,
                applied,
                known = migrations.len(),
                "machine settings written by a newer mictrace; leaving schema as is"
            );
            return Ok(());
        }
        for sql in &migrations[applied..] {
            tx.execute_batch(sql)?;
        }
        if applied < migrations.len() {
            tx.execute(
                "INSERT INTO schema_versions (owner, version) VALUES (?1, ?2)
                 ON CONFLICT(owner) DO UPDATE SET version = excluded.version",
                params![owner, migrations.len() as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Runs `f` against the connection, for owners' own queries. Keep `f`
    /// short: every clone of this handle waits on the same lock.
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        Ok(f(&mut self.lock())?)
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock can't leave the connection itself
        // inconsistent (SQLite rolls back an unfinished transaction), so a
        // poisoned lock is still safe to use.
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // --- Recent shows (core-owned) ---------------------------------------

    /// Records `path` as the most-recently-used show: it becomes
    /// [`last_show`](Self::last_show), and moves to the front of
    /// [`recent_shows`](Self::recent_shows) (deduplicated, capped at
    /// [`MAX_RECENT_SHOWS`]).
    pub fn remember_show(&self, path: &Path) -> Result<()> {
        let mut recents = self.recent_shows()?;
        recents.retain(|p| p != path);
        recents.insert(0, path.to_path_buf());
        recents.truncate(MAX_RECENT_SHOWS);
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM recent_shows", [])?;
            for (position, p) in recents.iter().enumerate() {
                tx.execute(
                    "INSERT INTO recent_shows (position, path) VALUES (?1, ?2)",
                    params![position as i64, p.to_string_lossy()],
                )?;
            }
            tx.commit()
        })
    }

    /// Recent shows, most-recently-used first. Doesn't check that the files
    /// still exist: callers that try to read each one (the setup wizard's
    /// Load screen) skip missing and corrupt ones the same way.
    pub fn recent_shows(&self) -> Result<Vec<PathBuf>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT path FROM recent_shows ORDER BY position")?;
            let paths = stmt
                .query_map([], |row| row.get::<_, String>(0))?
                .map(|r| r.map(PathBuf::from))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(paths)
        })
    }

    /// The show to silently reopen at launch: the most recently saved or
    /// opened one, if any.
    pub fn last_show(&self) -> Result<Option<PathBuf>> {
        Ok(self.recent_shows()?.into_iter().next())
    }
}

fn open_checked(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // `quick_check` is what actually reads the file: `open` alone succeeds
    // on garbage, and `journal_mode` would fail with a less clear error.
    let check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(check),
        )
        .into());
    }
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;
    Ok(conn)
}

fn corrupt_path(path: &Path) -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    sidecar(path, &format!(".corrupt-{secs}"))
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory per test, so tests running in parallel never share
    /// a database file.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-test-{}-machine-settings-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn default_path_ends_in_settings_db() {
        if let Some(path) = default_path() {
            assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(FILE_NAME));
        }
    }

    #[test]
    fn recent_shows_are_mru_deduplicated_and_capped() {
        let store = MachineSettings::in_memory();
        assert_eq!(store.last_show().unwrap(), None);

        store.remember_show(Path::new("/shows/a.mictrace")).unwrap();
        store.remember_show(Path::new("/shows/b.mictrace")).unwrap();
        store.remember_show(Path::new("/shows/a.mictrace")).unwrap();
        assert_eq!(
            store.recent_shows().unwrap(),
            vec![
                PathBuf::from("/shows/a.mictrace"),
                PathBuf::from("/shows/b.mictrace")
            ]
        );
        assert_eq!(
            store.last_show().unwrap(),
            Some(PathBuf::from("/shows/a.mictrace"))
        );

        for i in 0..20 {
            store
                .remember_show(&PathBuf::from(format!("/shows/{i}.mictrace")))
                .unwrap();
        }
        let recents = store.recent_shows().unwrap();
        assert_eq!(recents.len(), MAX_RECENT_SHOWS);
        assert_eq!(recents[0], PathBuf::from("/shows/19.mictrace"));
    }

    #[test]
    fn survives_reopen_on_disk() {
        let dir = scratch_dir("reopen");
        let path = dir.join(FILE_NAME);
        MachineSettings::open(&path)
            .unwrap()
            .remember_show(Path::new("/shows/x.mictrace"))
            .unwrap();
        let reopened = MachineSettings::open(&path).unwrap();
        assert_eq!(
            reopened.last_show().unwrap(),
            Some(PathBuf::from("/shows/x.mictrace"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_handles_on_one_file_see_each_others_writes() {
        // A server and a client process on the same machine.
        let dir = scratch_dir("two-handles");
        let path = dir.join(FILE_NAME);
        let a = MachineSettings::open(&path).unwrap();
        let b = MachineSettings::open(&path).unwrap();
        a.remember_show(Path::new("/shows/from-a.mictrace"))
            .unwrap();
        assert_eq!(
            b.last_show().unwrap(),
            Some(PathBuf::from("/shows/from-a.mictrace"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_moved_aside_and_replaced() {
        let dir = scratch_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(
            &path,
            b"this is not a sqlite database, just junk bytes......",
        )
        .unwrap();

        let store = MachineSettings::open(&path).unwrap();
        assert_eq!(store.recent_shows().unwrap(), Vec::<PathBuf>::new());
        let aside: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(
            aside.len(),
            1,
            "the bad file is kept for inspection, not deleted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owners_migrate_independently_and_only_once() {
        let store = MachineSettings::in_memory();
        let v1: &[&str] = &["CREATE TABLE widget (id INTEGER PRIMARY KEY);"];
        let v2: &[&str] = &[
            "CREATE TABLE widget (id INTEGER PRIMARY KEY);",
            "ALTER TABLE widget ADD COLUMN name TEXT;",
        ];
        store.ensure_schema("desktop", v1).unwrap();
        // Re-running an already-applied list is a no-op, not a
        // "table already exists" error.
        store.ensure_schema("desktop", v1).unwrap();
        store.ensure_schema("desktop", v2).unwrap();
        store
            .with_conn(|c| c.execute("INSERT INTO widget (id, name) VALUES (1, 'x')", []))
            .unwrap();
        // Another owner's versions are its own; core's recents still work.
        store
            .ensure_schema("server", &["CREATE TABLE gadget (id INTEGER);"])
            .unwrap();
        store.remember_show(Path::new("/s.mictrace")).unwrap();
    }

    #[test]
    fn a_newer_schema_is_left_alone() {
        let store = MachineSettings::in_memory();
        store
            .ensure_schema(
                "desktop",
                &[
                    "CREATE TABLE t (a INTEGER);",
                    "ALTER TABLE t ADD COLUMN b INTEGER;",
                ],
            )
            .unwrap();
        // An older build that only knows v1 must neither fail nor re-run v1.
        store
            .ensure_schema("desktop", &["CREATE TABLE t (a INTEGER);"])
            .unwrap();
    }

    #[test]
    fn a_failed_migration_applies_nothing() {
        let store = MachineSettings::in_memory();
        let broken: &[&str] = &["CREATE TABLE ok (a INTEGER);", "THIS IS NOT SQL;"];
        assert!(store.ensure_schema("desktop", broken).is_err());
        let ok_exists = store
            .with_conn(|c| {
                c.query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name = 'ok'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
            })
            .unwrap();
        assert_eq!(ok_exists, 0, "the whole list runs in one transaction");
    }
}
