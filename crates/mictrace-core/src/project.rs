//! Project file persistence (spec/01-architecture.md §Configuration &
//! persistence, spec/04-data-model.md §4.6): human-diffable JSON, autosaved on
//! a 2 s debounce with `.bak` rotation so a crash mid-write never leaves a
//! half-written file as the only copy.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::marked_events::MarkedEvent;
use crate::patch::Patch;
use crate::telemetry_cfg::{BindingTable, TelemetrySourceConfig};

/// Full `Channel` entity (actor, receiver/mic links, alert overrides, ...)
/// lands with M3-M5; M1 only needs enough to patch and label a channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelEntry {
    pub id: u16,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub patch: Patch,
    pub channels: Vec<ChannelEntry>,
    /// Manual fault labels (spec/04 §4.8) — persisted like everything else
    /// in the project file (M3.10).
    #[serde(default)]
    pub marked_events: Vec<MarkedEvent>,
    /// Configured wireless-receiver telemetry sources (spec/04 §4.5/§4.6,
    /// TODO M5.4) — persisted like everything else in the project file.
    #[serde(default)]
    pub telemetry_sources: Vec<TelemetrySourceConfig>,
    /// The channel <-> receiver-channel binding table (spec/04 §4.5, TODO
    /// M5.4).
    #[serde(default)]
    pub bindings: BindingTable,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project.mictrace")
        .to_string();
    name.push_str(".bak");
    path.with_file_name(name)
}

impl Project {
    pub fn load(path: &Path) -> Result<Self, ProjectError> {
        let data = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&data)?)
    }

    /// Writes the project as pretty JSON via a temp-file + rename (atomic on
    /// the same filesystem), rotating any existing file to `<name>.bak`
    /// first — a crash mid-write leaves the previous good save recoverable.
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

/// Tracks a "dirty since" timestamp and reports (once) when the 2 s autosave
/// debounce (spec/01-architecture.md) has elapsed. Takes an explicit `Instant`
/// rather than reading the clock itself so tests don't need to sleep.
pub struct Autosave {
    debounce: Duration,
    pending_since: Option<Instant>,
}

impl Autosave {
    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            debounce,
            pending_since: None,
        }
    }

    pub fn new() -> Self {
        Self::with_debounce(Duration::from_secs(2))
    }

    /// Call whenever the project changes. The debounce window starts on the
    /// *first* change since the last save, not restarted by every keystroke.
    pub fn mark_dirty_at(&mut self, now: Instant) {
        if self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
    }

    /// Call periodically (e.g. once per UI frame). Returns `true` exactly
    /// once when the debounce window has elapsed, clearing the pending state.
    pub fn should_save_at(&mut self, now: Instant) -> bool {
        match self.pending_since {
            Some(since) if now.duration_since(since) >= self.debounce => {
                self.pending_since = None;
                true
            }
            _ => false,
        }
    }
}

impl Default for Autosave {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique per call — PID plus a process-wide counter, not a timestamp:
    /// two parallel test threads can read identical `SystemTime` nanos, and
    /// colliding paths also collide on `save`'s derived `.tmp` file (one
    /// thread's rename consumes the other's temp file).
    fn temp_path(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "mictrace-test-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn save_then_load_round_trips() {
        let path = temp_path("round-trip.mictrace");
        let mut project = Project::default();
        project.patch.set(1, 1);
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
        });
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn marked_events_persist_in_project_file() {
        use crate::marked_events::{FaultClass, FeatureSample, FeatureSlice};
        use std::collections::HashMap;

        let path = temp_path("marked-events-round-trip.mictrace");
        let mut mic_links = HashMap::new();
        mic_links.insert(1u16, 7u32);

        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
        });
        project.marked_events.push(MarkedEvent::create(
            1,
            1,
            48_000..96_000,
            Some(FaultClass::Moisture),
            FeatureSlice::new(vec![FeatureSample {
                at: 48_000,
                rms_db: -18.0,
                peak_db: -9.0,
                fd_score: 72.0,
                moisture: true,
                click_rate: 1.5,
                hf_ratio: 0.2,
                dropout: false,
                dc_offset: 0.0,
                mute_stuck: false,
                lf_thump: 0.0,
                click_low: 0.0,
                rattle: 0.0,
                env_ceiling: false,
            }]),
            "tech1".into(),
            60_000,
            &mic_links,
        ));

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.marked_events[0].mic, Some(7));
        assert_eq!(loaded.marked_events[0].class, Some(FaultClass::Moisture));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// A project file saved before M3.10 (no `marked_events` key) — and, as
    /// of M5.4, before `telemetry_sources`/`bindings` existed either — must
    /// still load: every field added since v1's original JSON shape is
    /// `#[serde(default)]`, so an old save with none of them present still
    /// loads with empty/default values rather than failing to parse.
    #[test]
    fn project_file_without_marked_events_field_loads_with_empty_vec() {
        let path = temp_path("legacy-no-marked-events.mictrace");
        fs::write(&path, r#"{"patch":{"entries":[]},"channels":[]}"#).expect("write legacy json");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.marked_events, Vec::new());
        assert_eq!(loaded.telemetry_sources, Vec::new());
        assert_eq!(
            loaded.bindings,
            crate::telemetry_cfg::BindingTable::default()
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn second_save_rotates_previous_into_bak() {
        let path = temp_path("rotate-bak.mictrace");
        let mut first = Project::default();
        first.channels.push(ChannelEntry {
            id: 1,
            name: "First".into(),
        });
        first.save(&path).expect("first save");

        let mut second = first.clone();
        second.channels[0].name = "Second".into();
        second.save(&path).expect("second save");

        let bak_path = backup_path(&path);
        let bak = Project::load(&bak_path).expect("load backup");
        assert_eq!(bak.channels[0].name, "First");
        let current = Project::load(&path).expect("load current");
        assert_eq!(current.channels[0].name, "Second");

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&bak_path);
    }

    #[test]
    fn autosave_waits_for_debounce_then_fires_once() {
        let t0 = Instant::now();
        let mut autosave = Autosave::with_debounce(Duration::from_secs(2));
        autosave.mark_dirty_at(t0);

        assert!(!autosave.should_save_at(t0 + Duration::from_millis(500)));
        assert!(autosave.should_save_at(t0 + Duration::from_secs(3)));
        // Fires only once; subsequent polls are false until marked dirty again.
        assert!(!autosave.should_save_at(t0 + Duration::from_secs(4)));
    }

    #[test]
    fn autosave_ignores_repeated_dirty_marks_within_window() {
        let t0 = Instant::now();
        let mut autosave = Autosave::with_debounce(Duration::from_secs(2));
        autosave.mark_dirty_at(t0);
        // A second edit 1s later must not push the window back to t0+1s+2s.
        autosave.mark_dirty_at(t0 + Duration::from_secs(1));
        assert!(autosave.should_save_at(t0 + Duration::from_millis(2100)));
    }
}
