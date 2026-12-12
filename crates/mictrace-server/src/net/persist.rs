//! Where `net`'s on-disk state lives (spec/01 §Configuration & persistence,
//! rev. 2026-12-11), and the one-time moves out of where it used to live.
//!
//! - **Tables** ([`crate::net::pairing::PairedClientsStore`],
//!   [`crate::net::tofu::TofuStore`]) are in `settings.db`
//!   (`mictrace_core::machine_settings`), each under its own schema owner.
//!   Before that they were JSON files in the platform *config* dir;
//!   [`take_legacy_json_at`] reads one of those once for import and deletes it.
//! - **TLS identity keys** stay separate `0600` PEM files, beside
//!   `settings.db` in the machine settings dir ([`key_path`]). Secrets don't
//!   go in a general settings database, and losing one is a different kind
//!   of failure: a lost server key silently breaks every client's TOFU pin
//!   (03 §3.1), where a lost settings row just costs a re-pair.
//!
//! The machine settings dir is the platform's `data_local_dir`; the old
//! location was `config_dir`. They're the same directory on macOS, so
//! nothing moves there. On Windows (Roaming → Local) and Linux
//! (`~/.config` → `~/.local/share`) they differ.

use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::de::DeserializeOwned;

/// The pre-2026-12-11 platform config dir, where the JSON stores and keys
/// used to live. `None` with no resolvable home directory.
fn legacy_dir() -> Option<PathBuf> {
    ProjectDirs::from("org", "mictrace", "mictrace").map(|dirs| dirs.config_dir().to_path_buf())
}

/// Where the identity key `file_name` lives: the machine settings dir.
///
/// If it isn't there yet but a key exists at the old location, the key is
/// **moved** first, never regenerated: a fresh server key would make every
/// paired client refuse this server (03 §3.1), with nothing on screen
/// explaining why. A rename keeps the file's `0600` mode; across
/// filesystems, a copy (which keeps the mode on Unix) then a remove. If the
/// move fails, the old path is returned so the existing key keeps being
/// used rather than a new one minted beside it.
pub(crate) fn key_path(file_name: &str) -> Option<PathBuf> {
    let new = mictrace_core::machine_settings::default_dir()?.join(file_name);
    let old = legacy_dir().map(|dir| dir.join(file_name));
    match old {
        Some(old) => Some(move_key_if_needed(&old, &new)),
        None => Some(new),
    }
}

/// [`key_path`]'s move, with both locations explicit for testing. Returns
/// the path the key should be read from.
fn move_key_if_needed(old: &Path, new: &Path) -> PathBuf {
    if old == new || new.exists() || !old.exists() {
        return new.to_path_buf();
    }
    let result = new
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| match fs::rename(old, new) {
            Ok(()) => Ok(()),
            Err(_) => fs::copy(old, new).and_then(|_| fs::remove_file(old)),
        });
    match result {
        Ok(()) => {
            tracing::info!(from = %old.display(), to = %new.display(), "moved TLS identity key");
            new.to_path_buf()
        }
        Err(err) => {
            // Don't leave a half-copied key for the next launch to trust.
            if new.exists() && old.exists() {
                let _ = fs::remove_file(new);
            }
            tracing::warn!(from = %old.display(), to = %new.display(), error = %err, "could not move TLS identity key; using it where it is");
            old.to_path_buf()
        }
    }
}

/// Where `store` should import the pre-2026-12-11 JSON store `file_name`
/// from: the old config dir, but **only when `store` is this machine's real
/// `settings.db`** (`machine_settings::default_path`). Any other store, on
/// disk or in memory, gets `None`. The legacy import deletes the JSON it
/// reads, so a store opened anywhere else (a test's scratch database) must
/// never reach for the real files: an earlier version of this check only
/// asked "is it on disk?", and a test run consumed a developer's real
/// pairing and known-server files that way.
pub(crate) fn legacy_json_for(
    store: &mictrace_core::machine_settings::MachineSettings,
    file_name: &str,
) -> Option<PathBuf> {
    let real = mictrace_core::machine_settings::default_path()?;
    if store.path()? != real.as_path() {
        return None;
    }
    legacy_dir().map(|dir| dir.join(file_name))
}

/// The pre-2026-12-11 JSON store at `path`, if one exists: parsed, then
/// deleted. Called only when the store's table is empty, so it runs once.
/// An unreadable file is logged and deleted too: it's not worth failing a
/// launch over, and losing it costs a re-pair or one TOFU prompt.
pub(crate) fn take_legacy_json_at<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    let parsed = serde_json::from_str(&text)
        .map_err(|err| {
            tracing::warn!(path = %path.display(), error = %err, "ignoring unreadable legacy store");
        })
        .ok();
    let _ = fs::remove_file(path);
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mictrace-persist-test-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_key_at_the_old_location_is_moved_not_regenerated() {
        let dir = scratch("move");
        let old = dir.join("config/server_identity.pem");
        let new = dir.join("data/server_identity.pem");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, "KEY").unwrap();

        assert_eq!(move_key_if_needed(&old, &new), new);
        assert_eq!(fs::read_to_string(&new).unwrap(), "KEY");
        assert!(!old.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_moved_key_keeps_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode");
        let old = dir.join("config/k.pem");
        let new = dir.join("data/k.pem");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, "KEY").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o600)).unwrap();

        move_key_if_needed(&old, &new);
        let mode = fs::metadata(&new).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_already_at_the_new_location_wins_and_the_old_is_left_alone() {
        let dir = scratch("both");
        let old = dir.join("old.pem");
        let new = dir.join("new.pem");
        fs::write(&old, "OLD").unwrap();
        fs::write(&new, "NEW").unwrap();

        assert_eq!(move_key_if_needed(&old, &new), new);
        assert_eq!(fs::read_to_string(&new).unwrap(), "NEW");
        assert!(old.exists(), "never delete a key we didn't move");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_directory_or_no_old_key_is_a_no_op() {
        let dir = scratch("noop");
        let path = dir.join("k.pem");
        assert_eq!(move_key_if_needed(&path, &path), path);
        assert_eq!(move_key_if_needed(&dir.join("missing.pem"), &path), path);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression: only the real `settings.db` imports (and so deletes)
    /// the real legacy JSON.
    #[test]
    fn a_store_other_than_the_real_one_never_points_at_the_real_legacy_files() {
        let dir = scratch("not-the-real-store");
        let on_disk =
            mictrace_core::machine_settings::MachineSettings::open(&dir.join("settings.db"))
                .unwrap();
        assert_eq!(legacy_json_for(&on_disk, "paired_clients.json"), None);
        let in_memory = mictrace_core::machine_settings::MachineSettings::in_memory();
        assert_eq!(legacy_json_for(&in_memory, "paired_clients.json"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_json_is_parsed_once_then_deleted() {
        let dir = scratch("json");
        let path = dir.join("store.json");
        fs::write(&path, r#"{"a": 1}"#).unwrap();
        let value: Option<serde_json::Value> = take_legacy_json_at(&path);
        assert_eq!(value.unwrap()["a"], 1);
        assert!(!path.exists());
        assert!(take_legacy_json_at::<serde_json::Value>(&path).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_legacy_json_is_dropped() {
        let dir = scratch("bad-json");
        let path = dir.join("store.json");
        fs::write(&path, "{ not json").unwrap();
        assert!(take_legacy_json_at::<serde_json::Value>(&path).is_none());
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
