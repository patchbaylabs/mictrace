//! Project file persistence (spec/01-architecture.md §Configuration &
//! persistence, spec/04-data-model.md §4.6): human-diffable JSON, autosaved on
//! a 2 s debounce with `.bak` rotation so a crash mid-write never leaves a
//! half-written file as the only copy.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::groups::{Group, Snapshot};
use crate::marked_events::MarkedEvent;
use crate::mic_check::CheckState;
use crate::mic_inventory::{MicAssetId, MicInventory};
use crate::notebook::Notebook;
use crate::patch::OutputPatch;
use crate::patch::Patch;
use crate::telemetry_cfg::{BindingTable, TelemetrySourceConfig};

/// Full `Channel` entity (actor, receiver/mic links, alert overrides, ...)
/// lands with M3-M5; M1 only needs enough to patch and label a channel.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelEntry {
    pub id: u16,
    pub name: String,
    /// The physical mic asset patched to this channel tonight (spec/04
    /// §4.1/§4.7), or `None` if unlinked — an unlinked channel simply
    /// accrues no fingerprint (spec/04 §4.7). `#[serde(default)]` so
    /// projects saved before M5.7 (no `mic_link` key at all) still load.
    /// A mid-show mic swap (spec/04 §4.7: "one-field edit") is exactly a
    /// plain assignment to this field — see
    /// `crate::mic_inventory::mic_swap_note_text` for the (not yet wired to
    /// a real Notebook) auto-note hook.
    #[serde(default)]
    pub mic_link: Option<MicAssetId>,
    /// spec/04 §4.1/§4.2's tri-state mic-check mark (spec/05 §5.6, TODO
    /// M5.10) -- `#[serde(default)]` so projects saved before this task (no
    /// `mic_check` key at all) still load, every channel defaulting to
    /// `CheckState::Unchecked` (that type's own `#[default]`), same
    /// "legacy save loads as if the field had always held its default"
    /// convention `mic_link` above already established at M5.7.
    #[serde(default)]
    pub mic_check: CheckState,
    /// spec/04 §4.1's `actor: ActorProfile?` — this channel's bound
    /// actor/performer, edited via the card context menu's "Edit actor…"
    /// (spec/05 §5.2, TODO M5.11). `#[serde(default)]` so projects saved
    /// before this task (no `actor` key at all) still load, every channel
    /// defaulting to unbound — same "legacy save loads as if the field had
    /// always held its default" convention `mic_link`/`mic_check` above
    /// already established.
    #[serde(default)]
    pub actor: Option<crate::actor::ActorProfile>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub patch: Patch,
    /// Where the stereo monitor mix lands on the output device (spec/05
    /// §5.9's Patch editor → Output tab). `#[serde(default)]` so projects
    /// saved before this existed still load — they get an empty patch, which
    /// `app.rs` fills in with `OutputPatch::stereo_front()`, i.e. exactly the
    /// output-1/output-2 routing the callback used to hardcode.
    #[serde(default)]
    pub output_patch: OutputPatch,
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
    /// Physical mic assets + health fingerprints (spec/04 §4.1/§4.7, TODO
    /// M5.7) — persisted like everything else in the project file.
    #[serde(default)]
    pub mic_inventory: MicInventory,
    /// Groups (spec/04 §4.1, TODO M5.9) — persisted like everything else in
    /// the project file; wire-synced to clients (`crate::wire::
    /// build_state_snapshot`) since group colors/membership affect what
    /// every connected card grid renders.
    #[serde(default)]
    pub groups: Vec<Group>,
    /// Per-group saved member state (spec/04 §4.4, TODO M5.9) — project-only:
    /// unlike `groups` itself, the saved presets aren't wire-synced (a
    /// recall's *effects* still broadcast through the ordinary per-field
    /// delta paths, `crate::groups::apply_snapshot`'s own doc comment), so
    /// Snapshot save/recall is a server-mode-only surface today, same scope
    /// cut `mic_asset_view`'s M5.8 doc comment already established for the
    /// mic inventory's own UI.
    #[serde(default)]
    pub snapshots: Vec<Snapshot>,
    /// Entries: tagged to Show/Channel/Actor, auto vs. manual (spec/04
    /// §4.1, spec/05 §5.7, TODO M5.11) — persisted like everything else in
    /// the project file; wire-synced to clients (`crate::wire::
    /// build_state_snapshot`) per spec/03 §3.3's `Command::AddNote` and
    /// TODO.md's M6 note that "iOS mic check + notebook + alert list" ride
    /// the same command path.
    #[serde(default)]
    pub notebook: Notebook,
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
            mic_link: None,
            mic_check: Default::default(),
            actor: None,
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
            mic_link: None,
            mic_check: Default::default(),
            actor: None,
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
    /// of M5.4, before `telemetry_sources`/`bindings` existed either, as of
    /// M5.7, before `mic_inventory` existed either, as of M5.9, before
    /// `groups`/`snapshots` existed either, and as of M5.11, before
    /// `notebook` existed either — must still load: every field added since
    /// v1's original JSON shape is `#[serde(default)]`, so an old save with
    /// none of them present still loads with empty/default values rather
    /// than failing to parse.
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
        assert_eq!(
            loaded.mic_inventory,
            crate::mic_inventory::MicInventory::default()
        );
        assert_eq!(loaded.groups, Vec::new());
        assert_eq!(loaded.snapshots, Vec::new());
        assert_eq!(loaded.notebook, Notebook::default());
        let _ = fs::remove_file(&path);
    }

    /// Notebook entries (spec/04 §4.1, TODO M5.11) round-trip through
    /// save/load exactly like every other project field.
    #[test]
    fn notebook_persists_in_project_file() {
        use crate::notebook::NoteTarget;

        let path = temp_path("notebook-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor: None,
        });
        project.notebook.add_manual(
            480_000,
            "Cole",
            "buzzing on cue 12",
            NoteTarget::Channel(1),
            vec!["rf".into()],
        );
        project
            .notebook
            .add_auto(500_000, "Mic check complete 1/1", NoteTarget::Show, None);

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.notebook.entries().len(), 2);
        assert!(!loaded.notebook.entries()[0].auto);
        assert!(loaded.notebook.entries()[1].auto);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// A channel's bound `ActorProfile` (spec/04 §4.1, TODO M5.11) round-
    /// trips through save/load exactly like every other channel field.
    #[test]
    fn actor_profile_persists_in_project_file() {
        use crate::actor::ActorProfile;

        let path = temp_path("actor-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor: Some(ActorProfile {
                name: "Anna".into(),
                role: "Lead".into(),
                photo: Some("actors/anna.jpg".into()),
                pronouns: Some("she/her".into()),
                notes: vec![],
            }),
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.channels[0].actor.as_ref().unwrap().name, "Anna");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// A channel entry saved before this task (no `actor` key at all) must
    /// still load, defaulting to unbound — same legacy-load convention as
    /// [`channel_entry_without_mic_link_field_loads_as_unlinked`].
    #[test]
    fn channel_entry_without_actor_field_loads_as_unbound() {
        let path = temp_path("legacy-no-actor.mictrace");
        fs::write(
            &path,
            r#"{"patch":{"entries":[]},"channels":[{"id":1,"name":"Lav 12"}]}"#,
        )
        .expect("write legacy json");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.channels[0].actor, None);
        let _ = fs::remove_file(&path);
    }

    /// Groups (spec/04 §4.1) and their snapshots (spec/04 §4.4) round-trip
    /// through save/load exactly like every other project field.
    #[test]
    fn groups_and_snapshots_persist_in_project_file() {
        use crate::groups::{Group, GroupColor, MemberState, Snapshot};

        let path = temp_path("groups-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor: None,
        });
        project.groups.push(Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1],
        });
        project.snapshots.push(Snapshot {
            id: 0,
            group: 0,
            name: "Act 1 cast".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![MemberState {
                channel: 1,
                name: "Lav 12".into(),
                alert_overrides: None,
                mic_check_reset_policy: crate::groups::MicCheckResetPolicy::default(),
            }],
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.groups.len(), 1);
        assert_eq!(loaded.snapshots.len(), 1);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// A project file saved before M5.7 whose `channels` entries predate
    /// `mic_link` entirely (just `id`/`name`, spec/04 §4.1's M1-era shape)
    /// must still load, with every channel defaulting to unlinked.
    #[test]
    fn channel_entry_without_mic_link_field_loads_as_unlinked() {
        let path = temp_path("legacy-no-mic-link.mictrace");
        fs::write(
            &path,
            r#"{"patch":{"entries":[]},"channels":[{"id":1,"name":"Lav 12"}]}"#,
        )
        .expect("write legacy json");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.channels[0].mic_link, None);
        let _ = fs::remove_file(&path);
    }

    /// A project file saved before this task (M5.10) whose `channels`
    /// entries predate `mic_check` entirely must still load, with every
    /// channel defaulting to `Unchecked` -- same legacy-load convention as
    /// [`channel_entry_without_mic_link_field_loads_as_unlinked`] above.
    #[test]
    fn channel_entry_without_mic_check_field_loads_as_unchecked() {
        let path = temp_path("legacy-no-mic-check.mictrace");
        fs::write(
            &path,
            r#"{"patch":{"entries":[]},"channels":[{"id":1,"name":"Lav 12"}]}"#,
        )
        .expect("write legacy json");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.channels[0].mic_check, CheckState::Unchecked);
        let _ = fs::remove_file(&path);
    }

    /// Per-channel `mic_check` (spec/04 §4.2, TODO M5.10) round-trips through
    /// save/load exactly like every other project field.
    #[test]
    fn mic_check_persists_in_project_file() {
        let path = temp_path("mic-check-round-trip.mictrace");
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: CheckState::Checked {
                by: "Cole".into(),
                at: 480_000,
            },
            actor: None,
        });
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(
            loaded.channels[0].mic_check,
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000
            }
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// Mic inventory (spec/04 §4.7) and per-channel `mic_link` round-trip
    /// through save/load exactly like every other project field.
    #[test]
    fn mic_inventory_and_mic_link_persist_in_project_file() {
        use crate::mic_inventory::{Date, ShowFingerprint};

        let path = temp_path("mic-inventory-round-trip.mictrace");
        let mut project = Project::default();
        let mic_id = project.mic_inventory.add("H-14", "DPA 4061");
        project
            .mic_inventory
            .get_mut(mic_id)
            .unwrap()
            .push_fingerprint(ShowFingerprint {
                date: Date::from_ymd(2026, 1, 1),
                spectral_tilt: 0.3,
                hf_ratio: 0.3,
                noise_floor_dbfs: -65.0,
                rel_sensitivity_db: 0.0,
                clicks_per_hour: 1.0,
                qualified_secs: 3600,
            });
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: Some(mic_id),
            mic_check: Default::default(),
            actor: None,
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.channels[0].mic_link, Some(mic_id));
        assert_eq!(loaded.mic_inventory.assets.len(), 1);
        assert_eq!(loaded.mic_inventory.assets[0].fingerprint.len(), 1);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    #[test]
    fn second_save_rotates_previous_into_bak() {
        let path = temp_path("rotate-bak.mictrace");
        let mut first = Project::default();
        first.channels.push(ChannelEntry {
            id: 1,
            name: "First".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor: None,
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
