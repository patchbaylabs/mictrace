//! Shared atomic-JSON-file persistence for `net`'s two small on-disk
//! stores — [`crate::net::pairing::PairedClientsStore`] and
//! [`crate::net::tofu::TofuStore`]. Same platform config dir convention as
//! `identity.rs`'s key file (spec/01 §Configuration & persistence: the
//! `directories` crate, e.g. `~/Library/Application Support/
//! org.mictrace.mictrace` on macOS, `~/.config/mictrace` on Linux,
//! `%APPDATA%\mictrace\mictrace\config` on Windows).
//!
//! Unlike `identity.rs`'s key file (written once at first run, read many
//! times), these two stores write on every mutation — a revoke, a
//! permission edit, a fresh TOFU record — so a naive in-place `fs::write`
//! risks a reader (or a crash mid-write) observing a half-written file.
//! Write-to-temp-then-`rename` is atomic on every platform this project
//! targets (POSIX `rename(2)`, Windows `MoveFileEx` via `std::fs::rename`),
//! so a concurrent read only ever sees the old complete file or the new
//! complete file, never a partial one.
//!
//! Both stores treat a missing *or corrupt* file the same way: log a
//! warning and start from an empty table rather than hard-erroring like
//! `identity.rs`'s TLS key does. That's a deliberate, narrower failure mode
//! than the key's: losing a persisted server key would *silently*
//! invalidate every paired client's TOFU pin (nothing on screen explains
//! why); losing this data just means already-paired clients see the
//! six-digit pairing prompt again next connect — visible, self-explanatory,
//! and self-healing (the store re-persists correctly the moment anything
//! pairs/reconnects again).

use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::de::DeserializeOwned;
use serde::Serialize;

const QUALIFIER: &str = "org";
const ORGANIZATION: &str = "mictrace";
const APPLICATION: &str = "mictrace";

/// The platform config dir joined with `file_name` — the same directory
/// `identity.rs`'s `default_key_path` resolves against. `None` if the
/// platform config dir itself can't be resolved (no `$HOME`, sandboxed
/// environment, ...).
pub(crate) fn config_dir_file(file_name: &str) -> Option<PathBuf> {
    ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
        .map(|dirs| dirs.config_dir().join(file_name))
}

/// Loads and JSON-decodes `path`, returning `T::default()` if the file
/// doesn't exist yet (first run) or fails to parse (this module's doc
/// comment covers why a corrupt file here is log-and-recover, not a hard
/// error).
pub(crate) fn read_json_or_default<T: Default + DeserializeOwned>(path: &Path) -> T {
    match fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str(&contents) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "persisted store is corrupt; starting empty");
                T::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => T::default(),
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "failed to read persisted store; starting empty");
            T::default()
        }
    }
}

/// Serializes `value` to `path` via write-to-temp-then-rename (this
/// module's doc comment). Logs and returns on failure rather than
/// propagating an error: a store that fails to persist one mutation must
/// never crash the app or tear down an otherwise-healthy connection — the
/// in-memory table (the caller's source of truth for the rest of this
/// process's life) is already updated either way.
pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) {
    let Some(parent) = path.parent() else {
        tracing::warn!(path = %path.display(), "persisted store path has no parent directory");
        return;
    };
    if let Err(err) = fs::create_dir_all(parent) {
        tracing::warn!(path = %parent.display(), error = %err, "failed to create config directory");
        return;
    }
    let json = match serde_json::to_vec_pretty(value) {
        Ok(json) => json,
        Err(err) => {
            tracing::warn!(error = %err, "failed to serialize store for persistence");
            return;
        }
    };
    let tmp_path = path.with_extension("json.tmp");
    if let Err(err) = fs::write(&tmp_path, &json) {
        tracing::warn!(path = %tmp_path.display(), error = %err, "failed to write temp file");
        return;
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        tracing::warn!(path = %path.display(), error = %err, "failed to atomically rename temp file into place");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
    struct Sample {
        n: u32,
        label: String,
    }

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mictrace-persist-test-{tag}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn missing_file_reads_as_default() {
        let path = temp_path("missing").join("nope.json");
        let value: Sample = read_json_or_default(&path);
        assert_eq!(value, Sample::default());
    }

    #[test]
    fn corrupt_file_reads_as_default_not_an_error() {
        let dir = temp_path("corrupt");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("store.json");
        fs::write(&path, "not json at all").expect("write garbage");

        let value: Sample = read_json_or_default(&path);
        assert_eq!(value, Sample::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_then_read_round_trips_via_temp_and_rename() {
        let dir = temp_path("roundtrip");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("store.json");

        let value = Sample {
            n: 7,
            label: "hello".into(),
        };
        write_json_atomic(&path, &value);
        // The temp file must not linger after a successful rename.
        assert!(!path.with_extension("json.tmp").exists());
        assert!(path.exists());

        let loaded: Sample = read_json_or_default(&path);
        assert_eq!(loaded, value);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_write_atomically_replaces_the_first() {
        let dir = temp_path("overwrite");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("store.json");

        write_json_atomic(
            &path,
            &Sample {
                n: 1,
                label: "first".into(),
            },
        );
        write_json_atomic(
            &path,
            &Sample {
                n: 2,
                label: "second".into(),
            },
        );

        let loaded: Sample = read_json_or_default(&path);
        assert_eq!(
            loaded,
            Sample {
                n: 2,
                label: "second".into()
            }
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
