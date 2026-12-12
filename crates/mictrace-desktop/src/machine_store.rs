//! This process's handle to the machine settings store (`settings.db`,
//! spec/01 §Configuration & persistence; the store itself is
//! `mictrace_core::machine_settings`).
//!
//! One handle per process, opened on first use. Under `cfg(test)` it's an
//! in-memory store instead of the real file: a test that constructs an app
//! must never read the developer's (or a CI runner's) real settings, nor
//! write to them. That isn't hypothetical: before this store existed, the
//! last-show pointer file had the same isolation for the same reason, after
//! a show a developer had open locally crashed an unrelated widget test.
//! Like that pointer file, the in-memory store is shared by every test in
//! one test binary.
//!
//! Opening the real store also runs the one-time import of the pre-store
//! `~/.mictrace/` pointer files ([`import_legacy_show_pointers`]).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use mictrace_core::machine_settings::MachineSettings;

/// The process-wide machine settings store.
pub fn get() -> &'static MachineSettings {
    static STORE: OnceLock<MachineSettings> = OnceLock::new();
    STORE.get_or_init(open)
}

#[cfg(test)]
fn open() -> MachineSettings {
    MachineSettings::in_memory()
}

#[cfg(not(test))]
fn open() -> MachineSettings {
    let store = MachineSettings::open_default();
    if let Some(dir) = legacy_dir() {
        import_legacy_show_pointers(&store, &dir);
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
    // Fails harmlessly while other legacy files (client alert settings,
    // until they move too) are still in it.
    let _ = std::fs::remove_dir(legacy_dir);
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

    #[test]
    fn the_process_store_is_in_memory_under_test() {
        assert_eq!(
            get().path(),
            None,
            "tests must never touch the real settings.db"
        );
    }

    #[test]
    fn imports_recents_with_the_last_show_first_then_removes_the_files() {
        let dir = legacy_dir("import");
        std::fs::write(
            dir.join(LEGACY_RECENT_SHOWS),
            "/s/b.mictrace\n/s/a.mictrace\n/s/c.mictrace\n",
        )
        .unwrap();
        std::fs::write(dir.join(LEGACY_LAST_SHOW), "/s/a.mictrace").unwrap();
        let store = MachineSettings::in_memory();

        import_legacy_show_pointers(&store, &dir);

        assert_eq!(
            store.recent_shows().unwrap(),
            vec![
                PathBuf::from("/s/a.mictrace"),
                PathBuf::from("/s/b.mictrace"),
                PathBuf::from("/s/c.mictrace"),
            ]
        );
        assert!(!dir.exists(), "an emptied legacy dir is removed");
    }

    #[test]
    fn an_existing_store_wins_and_stale_files_are_still_removed() {
        let dir = legacy_dir("store-wins");
        std::fs::write(dir.join(LEGACY_LAST_SHOW), "/s/old.mictrace").unwrap();
        std::fs::write(dir.join("client_alert_settings.json"), "{}").unwrap();
        let store = MachineSettings::in_memory();
        store.remember_show(Path::new("/s/new.mictrace")).unwrap();

        import_legacy_show_pointers(&store, &dir);

        assert_eq!(
            store.recent_shows().unwrap(),
            vec![PathBuf::from("/s/new.mictrace")]
        );
        assert!(!dir.join(LEGACY_LAST_SHOW).exists());
        assert!(dir.exists(), "files that haven't moved yet keep the dir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_to_import_is_a_no_op() {
        let dir = legacy_dir("empty");
        let store = MachineSettings::in_memory();
        import_legacy_show_pointers(&store, &dir);
        assert_eq!(store.recent_shows().unwrap(), Vec::<PathBuf>::new());
        assert!(dir.exists(), "a dir with no legacy pointers is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
