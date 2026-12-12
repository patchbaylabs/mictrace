//! This process's handle to the machine settings store (`settings.db`,
//! spec/01 §Configuration & persistence; the store itself is
//! `mictrace_core::machine_settings`).
//!
//! One `settings.db` per process, opened on first use ([`for_app`]). Under
//! `cfg(test)` each app gets its own in-memory store instead: a test that
//! constructs an app must never read the developer's (or a CI runner's) real
//! settings, nor write to them. That isn't hypothetical: before this store
//! existed, a show a developer had open locally crashed an unrelated widget
//! test through the last-show pointer file.
//!
//! Opening the real store also runs the one-time import of the files early
//! builds kept in `~/.mictrace/` ([`import_legacy_files`]).

use std::path::{Path, PathBuf};

use mictrace_core::machine_settings::MachineSettings;

use crate::alerts_panel::AlertSoundSettings;
use crate::machine_tables::{self, MachinePrefs};

/// The store a new `MictraceApp` keeps for its lifetime. In a real run,
/// every call returns a handle to the same `settings.db`, opened once per
/// process. Under `cfg(test)`, each call returns a **fresh** in-memory
/// store: every test that builds an app gets its own machine settings, so
/// one test changing (and, every frame, saving) a setting can't leak into
/// another test's app running in parallel.
pub fn for_app() -> MachineSettings {
    #[cfg(test)]
    {
        let store = MachineSettings::in_memory();
        machine_tables::ensure_schema(&store);
        store
    }
    #[cfg(not(test))]
    {
        static STORE: std::sync::OnceLock<MachineSettings> = std::sync::OnceLock::new();
        STORE.get_or_init(open).clone()
    }
}

#[cfg(not(test))]
fn open() -> MachineSettings {
    let store = MachineSettings::open_default();
    machine_tables::ensure_schema(&store);
    if let Some(dir) = legacy_dir() {
        import_legacy_files(&store, &dir);
    }
    store
}

/// The ad-hoc dot-directory early builds wrote to, which spec/01 now rules
/// out.
#[cfg(not(test))]
fn legacy_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".mictrace"))
}

const LEGACY_LAST_SHOW: &str = "last_show_path";
const LEGACY_RECENT_SHOWS: &str = "recent_show_paths";
const LEGACY_CLIENT_ALERTS: &str = "client_alert_settings.json";

/// Imports, then deletes, every file early builds wrote to `legacy_dir`
/// (`~/.mictrace/`), and the directory itself once it's empty.
pub fn import_legacy_files(store: &MachineSettings, legacy_dir: &Path) {
    import_legacy_show_pointers(store, legacy_dir);
    import_legacy_client_alerts(store, legacy_dir);
    // Fails harmlessly if anything else is still in it.
    let _ = std::fs::remove_dir(legacy_dir);
}

/// A client's Settings→Alerts, saved as JSON before machine settings
/// existed. Per-location view settings are now one set per machine, server
/// and client alike (spec/04 §4.3), so this becomes that set unless the
/// machine already has one. An unreadable file is dropped, not retried.
fn import_legacy_client_alerts(store: &MachineSettings, legacy_dir: &Path) {
    let file = legacy_dir.join(LEGACY_CLIENT_ALERTS);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return;
    };
    match serde_json::from_str::<AlertSoundSettings>(&text) {
        Ok(alerts) => {
            machine_tables::import_absent(
                store,
                &MachinePrefs {
                    alerts: Some(alerts),
                    ..MachinePrefs::default()
                },
                LEGACY_CLIENT_ALERTS,
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, path = %file.display(), "ignoring unreadable client alert settings");
        }
    }
    let _ = std::fs::remove_file(&file);
}

/// Moves the pre-`settings.db` show pointers (`last_show_path`, one path;
/// `recent_show_paths`, one path per line, most recent first) from
/// `legacy_dir` into `store`, then deletes them, and `legacy_dir` too once
/// it's empty.
///
/// Only imports into an empty recents list: if the store already has shows
/// (the import ran before, and an older build has since recreated the
/// files), the store wins and the stale files are just removed. Best-effort
/// throughout: a failure here costs a shorter Load-screen list, never a
/// launch.
pub fn import_legacy_show_pointers(store: &MachineSettings, legacy_dir: &Path) {
    let last_file = legacy_dir.join(LEGACY_LAST_SHOW);
    let recent_file = legacy_dir.join(LEGACY_RECENT_SHOWS);
    if !last_file.exists() && !recent_file.exists() {
        return;
    }

    let store_is_empty = store.recent_shows().map(|r| r.is_empty()).unwrap_or(false);
    if store_is_empty {
        let mut recents = read_paths(&recent_file);
        // The last-show pointer is the one to reopen at launch, so it must
        // end up first even if the two files disagree.
        if let Some(last) = read_paths(&last_file).into_iter().next() {
            recents.retain(|p| *p != last);
            recents.insert(0, last);
        }
        // `remember_show` puts each path first, so oldest goes in first.
        for path in recents.iter().rev() {
            if let Err(err) = store.remember_show(path) {
                tracing::warn!(error = %err, "could not import a recent show; leaving the old files in place");
                return;
            }
        }
        tracing::info!(count = recents.len(), from = %legacy_dir.display(), "imported recent shows into machine settings");
    }

    let _ = std::fs::remove_file(&last_file);
    let _ = std::fs::remove_file(&recent_file);
}

fn read_paths(file: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(file)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-test-{}-legacy-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn store() -> MachineSettings {
        let store = MachineSettings::in_memory();
        machine_tables::ensure_schema(&store);
        store
    }

    #[test]
    fn each_app_gets_its_own_in_memory_store_under_test() {
        let a = for_app();
        let b = for_app();
        assert_eq!(
            a.path(),
            None,
            "tests must never touch the real settings.db"
        );
        a.remember_show(Path::new("/s/only-in-a.mictrace")).unwrap();
        assert_eq!(
            b.last_show().unwrap(),
            None,
            "apps in parallel tests don't share settings"
        );
    }

    #[test]
    fn imports_every_legacy_file_then_removes_the_dir() {
        let dir = legacy_dir("import");
        std::fs::write(
            dir.join(LEGACY_RECENT_SHOWS),
            "/s/b.mictrace\n/s/a.mictrace\n/s/c.mictrace\n",
        )
        .unwrap();
        std::fs::write(dir.join(LEGACY_LAST_SHOW), "/s/a.mictrace").unwrap();
        let alerts = AlertSoundSettings {
            auto_clear_s: [5, 0, 0, 0, 0, 0],
            ..AlertSoundSettings::default()
        };
        std::fs::write(
            dir.join(LEGACY_CLIENT_ALERTS),
            serde_json::to_string(&alerts).unwrap(),
        )
        .unwrap();
        let store = store();

        import_legacy_files(&store, &dir);

        assert_eq!(
            store.recent_shows().unwrap(),
            vec![
                PathBuf::from("/s/a.mictrace"),
                PathBuf::from("/s/b.mictrace"),
                PathBuf::from("/s/c.mictrace"),
            ],
            "the last show is first"
        );
        assert_eq!(machine_tables::load(&store).alerts, Some(alerts));
        assert!(!dir.exists(), "an emptied legacy dir is removed");
    }

    #[test]
    fn an_existing_store_wins_and_stale_files_are_still_removed() {
        let dir = legacy_dir("store-wins");
        std::fs::write(dir.join(LEGACY_LAST_SHOW), "/s/old.mictrace").unwrap();
        std::fs::write(dir.join(LEGACY_CLIENT_ALERTS), "{ not json").unwrap();
        std::fs::write(dir.join("something-else"), "").unwrap();
        let store = store();
        store.remember_show(Path::new("/s/new.mictrace")).unwrap();

        import_legacy_files(&store, &dir);

        assert_eq!(
            store.recent_shows().unwrap(),
            vec![PathBuf::from("/s/new.mictrace")]
        );
        assert_eq!(
            machine_tables::load(&store).alerts,
            None,
            "unreadable JSON imports nothing"
        );
        assert!(!dir.join(LEGACY_LAST_SHOW).exists());
        assert!(!dir.join(LEGACY_CLIENT_ALERTS).exists());
        assert!(dir.exists(), "a file this build doesn't know keeps the dir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_to_import_is_a_no_op() {
        let dir = legacy_dir("empty");
        std::fs::write(dir.join("something-else"), "").unwrap();
        let store = store();
        import_legacy_files(&store, &dir);
        assert_eq!(store.recent_shows().unwrap(), Vec::<PathBuf>::new());
        assert!(machine_tables::load(&store).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
