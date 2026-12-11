//! A client's own Settings→Alerts (spec/04 §4.3, spec/05 §5.9): which kinds
//! it shows, each kind's chime, and each kind's auto-clear age. These are
//! per-location view settings, so a client keeps them on its own machine
//! rather than in a show file: a client never saves a show (the server owns
//! that), and the values it was using on the last connection should come
//! back on the next one, whatever the server has chosen for itself.
//!
//! Best-effort like the last-show pointer (`show_file::remember_last_show_path`):
//! a missing or unreadable file just means "use what this machine had", and a
//! failed write is logged, never surfaced as an error.

use std::fs;
use std::path::{Path, PathBuf};

use crate::alerts_panel::AlertSoundSettings;

/// Same `cfg(test)` redirection convention as `show_file`'s pointer files:
/// a test must never read or overwrite the real file in a home directory.
#[cfg(test)]
fn prefs_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "mictrace-test-{}-client-alert-settings.json",
        std::process::id()
    ))
}

#[cfg(not(test))]
fn prefs_path() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".mictrace")
        .join("client_alert_settings.json")
}

/// This machine's saved client alert settings, if any were saved and still
/// parse.
pub fn load() -> Option<AlertSoundSettings> {
    load_from(&prefs_path())
}

/// Saves `settings` as this machine's client alert settings.
pub fn save(settings: AlertSoundSettings) {
    save_to(&prefs_path(), settings);
}

fn load_from(path: &Path) -> Option<AlertSoundSettings> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(settings) => Some(settings),
        Err(err) => {
            tracing::warn!(error = %err, path = %path.display(), "ignoring unreadable client alert settings");
            None
        }
    }
}

fn save_to(path: &Path, settings: AlertSoundSettings) {
    let result = serde_json::to_string_pretty(&settings)
        .map_err(std::io::Error::other)
        .and_then(|json| {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(path, json)
        });
    if let Err(err) = result {
        tracing::warn!(error = %err, path = %path.display(), "could not save client alert settings");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts_panel::SoundLevel;
    use mictrace_core::alerts::AlertKind;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mictrace-test-{}-{name}.json", std::process::id()))
    }

    #[test]
    fn round_trips_every_per_location_setting() {
        let path = scratch("client-alert-roundtrip");
        let mut settings = AlertSoundSettings::default();
        settings.set_enabled_for(AlertKind::Silence, false);
        settings.set_auto_clear_for(AlertKind::Peak, 7);
        settings.set_level_for(AlertKind::LowRf, SoundLevel::Loud);
        save_to(&path, settings);
        assert_eq!(load_from(&path), Some(settings));
    }

    /// Prefs saved before the Interference kind existed carry five
    /// auto-clear slots and no `interference` level; they must still load
    /// rather than resetting every setting to defaults.
    #[test]
    fn prefs_saved_before_interference_still_load() {
        let path = scratch("client-alert-pre-interference");
        fs::write(
            &path,
            r#"{"peak":"Off","fd":"Soft","silence":"Soft","battery":"Off","rf":"Loud",
               "disabled_mask":4,"auto_clear_s":[7,0,0,0,30]}"#,
        )
        .unwrap();
        let loaded = load_from(&path).expect("legacy prefs load");
        assert_eq!(loaded.level_for(AlertKind::Peak), SoundLevel::Off);
        assert_eq!(loaded.level_for(AlertKind::LowRf), SoundLevel::Loud);
        assert!(!loaded.enabled_for(AlertKind::Silence));
        assert_eq!(loaded.auto_clear_for(AlertKind::LowRf), 30);
        assert_eq!(loaded.auto_clear_for(AlertKind::Interference), 0);
        assert_eq!(loaded.level_for(AlertKind::Interference), SoundLevel::Off);
        assert!(loaded.enabled_for(AlertKind::Interference));
    }

    #[test]
    fn missing_or_corrupt_file_loads_as_none() {
        assert_eq!(load_from(&scratch("client-alert-missing")), None);
        let path = scratch("client-alert-corrupt");
        fs::write(&path, "not json").unwrap();
        assert_eq!(load_from(&path), None);
    }
}
