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
//! One JSON file, same atomic-write-plus-`.bak`-rotation discipline as
//! `Project::save` (spec/01 §persistence) — just a superset of its fields,
//! via `#[serde(flatten)]` so `Project`'s own fields still land at the JSON
//! top level rather than nested under a `project` key (a `.mictrace` file
//! saved by an earlier build without desktop settings is just `Project`'s
//! JSON, and still loads here since every added field defaults).

use std::fs;
use std::path::{Path, PathBuf};

use mictrace_core::alerts::AlertThresholds;
use mictrace_core::project::{Project, ProjectError};
use serde::{Deserialize, Serialize};

use crate::alerts_panel::AlertSoundSettings;
use crate::settings::AudioSettings;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShowFile {
    #[serde(flatten)]
    pub project: Project,
    #[serde(default)]
    pub audio_settings: AudioSettings,
    #[serde(default)]
    pub alert_thresholds: AlertThresholds,
    #[serde(default)]
    pub alert_sound_settings: AlertSoundSettings,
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

/// Where the "last opened show" pointer lives: a plain-text file (not a
/// `.mictrace` project file itself) holding just the last show's path, so a
/// fresh launch can silently reopen it — "if it doesn't exist then start
/// new" means a missing/unreadable pointer (or a pointer to a since-deleted
/// show) is never an error, just nothing to reopen. Lives beside the app's
/// own home-relative conventions (`app.rs`'s `export_output_dir` does the
/// same `home_dir` fallback) rather than pulling in a config-dir crate for
/// one small file.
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

impl ShowFile {
    pub fn load(path: &Path) -> Result<Self, ProjectError> {
        let data = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&data)?)
    }

    /// Temp-file + rename (atomic on the same filesystem), rotating any
    /// existing file to `<name>.bak` first — same crash-safety rationale as
    /// `Project::save`.
    pub fn save(&self, path: &Path) -> Result<(), ProjectError> {
        if path.exists() {
            fs::copy(path, backup_path(path))?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("mictrace.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::project::ChannelEntry;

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
        });
        show.audio_settings.input_device = Some("Scarlett 18i20".into());
        show.alert_thresholds.scp_score = 42;
        show.alert_sound_settings.peak = crate::alerts_panel::SoundLevel::Off;

        show.save(&path).expect("save");
        let loaded = ShowFile::load(&path).expect("load");
        assert_eq!(show, loaded);
        let _ = fs::remove_file(&path);
    }

    /// A `.mictrace` file saved by an earlier build (just `Project`'s
    /// fields, no desktop settings) must still load, with the new fields
    /// defaulting.
    #[test]
    fn legacy_project_only_file_loads_with_default_desktop_settings() {
        let path = temp_path("legacy-project-only.mictrace");
        fs::write(&path, r#"{"patch":{"entries":[]},"channels":[]}"#).expect("write legacy json");
        let loaded = ShowFile::load(&path).expect("load");
        assert_eq!(loaded.audio_settings, AudioSettings::default());
        assert_eq!(loaded.alert_thresholds, AlertThresholds::default());
        assert_eq!(loaded.alert_sound_settings, AlertSoundSettings::default());
        let _ = fs::remove_file(&path);
    }
}
