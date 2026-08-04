//! Project file persistence (spec/01-architecture.md §Configuration &
//! persistence, spec/04-data-model.md §4.6): human-diffable JSON, autosaved on
//! a 2 s debounce with `.bak` rotation so a crash mid-write never leaves a
//! half-written file as the only copy.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mictrace_engine::ltc::Fps;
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
    /// spec/04 §4.1's `actor_link: ActorId?` — which
    /// `crate::actor::ActorLibrary` entry is bound to this channel (spec/05
    /// §5.11, TODO X.31), resolved for display by
    /// `ActorLibrary::profile_for`. Exactly the shape `mic_link` above
    /// already uses for the mic inventory. `#[serde(default)]` so projects
    /// saved before X.31 still load; [`Project::migrate`] then fills it in
    /// from [`Self::legacy_actor`].
    #[serde(default)]
    pub actor_link: Option<crate::actor::ActorId>,
    /// M5.11's per-channel embedded `actor: ActorProfile?`, kept **only**
    /// so projects saved before X.31 still carry their actors into
    /// [`Project::migrate`], which folds each one into the library and
    /// clears this. `skip_serializing_if` means the key disappears from the
    /// file on the first save after migrating rather than lingering as a
    /// second, silently-diverging copy of what the library now owns — so
    /// this is a read-once upgrade path, not a live field. Nothing outside
    /// `migrate` should ever read it.
    #[serde(default, rename = "actor", skip_serializing_if = "Option::is_none")]
    pub legacy_actor: Option<crate::actor::ActorProfile>,
}

/// Which raw device input carries SMPTE LTC timecode, if any (spec/02 §2.6,
/// spec/04 §4.2 rev. 2026-07-29). A *device input*, not a monitored channel:
/// timecode isn't a mic — designating it at the input level keeps it out of
/// the 128-channel grid entirely (no meters/FD/replay spent on it) and it
/// needs no patch entry. An input that *is* also patched to a channel still
/// decodes fine (the engine reads that channel's drained block instead of
/// the ring), it just costs the channel slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LtcConfig {
    /// 0-based device-input index on the capture device; `None` = no LTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_input: Option<u16>,
    /// Manual frame-rate override; `None` = auto-detect (the default —
    /// the decoder's rollover-based detection is authoritative for clean
    /// feeds, this exists for signals it might mis-lock on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_override: Option<Fps>,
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
    /// LTC source designation (spec/02 §2.6) — device-scoped like `patch`,
    /// so it lives in the project alongside it. `#[serde(default)]`: shows
    /// saved before this existed load with no LTC source, matching their
    /// behavior at the time they were saved.
    #[serde(default)]
    pub ltc: LtcConfig,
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
    /// spec/04 §4.1's `ActorLibrary` (TODO X.31) — the show's cast, each
    /// person held once, pointed at by `ChannelEntry::actor_link`.
    /// Project-only, like `mic_inventory`/`snapshots`: clients receive
    /// each channel's *resolved* profile in its `ChannelSnapshot`
    /// (`crate::wire::channel_snapshot`), never the library itself, so
    /// nothing on the wire had to change for X.31 (spec/05 §5.11's
    /// server-mode-only scope).
    #[serde(default)]
    pub actor_library: crate::actor::ActorLibrary,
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
        let mut project: Self = serde_json::from_str(&data)?;
        project.migrate();
        Ok(project)
    }

    /// Brings a just-deserialized project up to the current data model.
    /// Idempotent — safe to call on an already-migrated project, and safe
    /// to call twice.
    ///
    /// Today that means exactly one thing (TODO X.31): folding M5.11's
    /// per-channel `ChannelEntry::legacy_actor` profiles into
    /// `actor_library` and replacing them with an `actor_link`. Two
    /// channels carrying the same person's name collapse to one library
    /// entry (a name is how an operator identifies a performer, and the
    /// M5.11 UI gave no way to express "same actor, two packs" other than
    /// typing the name twice) — but a profile with a **blank** name always
    /// gets its own entry, since "" is not evidence that two role- or
    /// photo-only cards describe the same person.
    ///
    /// The first matching library entry wins; a second channel's
    /// same-named profile is dropped rather than merged field-by-field,
    /// so a de-duplicated actor keeps whichever role/pronouns/headshot the
    /// lowest-numbered channel carried. Merging non-empty fields across
    /// copies was considered and rejected: it would silently manufacture a
    /// profile that never existed on any card.
    ///
    /// Must be called on **every** load path. `Self::load` does it, and so
    /// does the desktop crate's `show_file::ShowFile::load`, which
    /// deserializes its own wrapper struct and therefore never goes
    /// through `Self::load`.
    pub fn migrate(&mut self) {
        for index in 0..self.channels.len() {
            let Some(profile) = self.channels[index].legacy_actor.take() else {
                continue;
            };
            // An all-default profile left behind by clearing every field in
            // M5.11's edit modal carries no identity to preserve
            // (`ActorProfile::is_empty`'s own doc comment) — drop it rather
            // than seeding the library with a blank row the operator would
            // have to notice and delete.
            if profile.is_empty() {
                continue;
            }
            let id = match self.actor_library.find_by_name(&profile.name) {
                Some(existing) => existing.id,
                None => self.actor_library.add(profile),
            };
            self.channels[index].actor_link = Some(id);
        }
    }

    /// Removes a library actor and clears every channel link pointing at
    /// it, so a removal can never leave a dangling `actor_link` behind
    /// (`crate::actor::ActorLibrary::remove`'s own doc comment).
    pub fn remove_actor(&mut self, id: crate::actor::ActorId) {
        self.actor_library.remove(id);
        crate::actor::unlink_actor(&mut self.channels, id);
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

    /// Whether a change is still waiting out the debounce window — i.e.
    /// whether the caller should keep polling [`Self::should_save_at`]
    /// (and keep its event loop awake to do so).
    pub fn is_pending(&self) -> bool {
        self.pending_since.is_some()
    }

    /// Drops any pending change without saving — for when it stops
    /// mattering before the debounce fires: the edit was reverted, or a
    /// manual save already wrote everything.
    pub fn clear(&mut self) {
        self.pending_since = None;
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
            actor_link: None,
            legacy_actor: None,
        });
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ltc_config_persists_and_is_absent_by_default() {
        let path = temp_path("ltc-round-trip.mictrace");
        let project = Project {
            ltc: LtcConfig {
                source_input: Some(31),
                fps_override: Some(Fps::Fps2997Df),
            },
            ..Project::default()
        };
        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.ltc, project.ltc);
        let _ = fs::remove_file(&path);

        // A pre-LTC project file (no `ltc` key at all) loads as "no source,
        // auto fps" — and a default config serializes to an empty object,
        // keeping untouched shows' JSON diff-clean.
        let mut value = serde_json::to_value(Project::default()).expect("to_value");
        value
            .as_object_mut()
            .expect("project serializes to an object")
            .remove("ltc");
        let bare: Project = serde_json::from_value(value).expect("pre-LTC project parses");
        assert_eq!(bare.ltc, LtcConfig::default());
        let json = serde_json::to_string(&Project::default()).expect("serialize");
        assert!(
            json.contains(r#""ltc":{}"#),
            "default LtcConfig should hold no keys: {json}"
        );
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
            actor_link: None,
            legacy_actor: None,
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
            actor_link: None,
            legacy_actor: None,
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

    /// The actor library (spec/04 §4.1, TODO X.31) and each channel's
    /// `actor_link` into it round-trip through save/load exactly like every
    /// other project field.
    #[test]
    fn actor_library_and_link_persist_in_project_file() {
        use crate::actor::ActorProfile;

        let path = temp_path("actor-round-trip.mictrace");
        let mut project = Project::default();
        let id = project.actor_library.add(ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: Some("she/her".into()),
            notes: vec![],
        });
        project.channels.push(ChannelEntry {
            id: 1,
            name: "Lav 12".into(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: Some(id),
            legacy_actor: None,
        });

        project.save(&path).expect("save");
        let loaded = Project::load(&path).expect("load");
        assert_eq!(project, loaded);
        assert_eq!(loaded.channels[0].actor_link, Some(id));
        assert_eq!(
            loaded
                .actor_library
                .profile_for(loaded.channels[0].actor_link)
                .map(|p| p.name.as_str()),
            Some("Anna")
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(backup_path(&path));
    }

    /// A channel entry saved before M5.11 (no `actor` key at all) must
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
        assert_eq!(loaded.channels[0].actor_link, None);
        assert!(loaded.actor_library.actors.is_empty());
        let _ = fs::remove_file(&path);
    }

    /// An M5.11-era project whose channels carry embedded `actor` profiles
    /// loads with those folded into the library and replaced by links
    /// (TODO X.31) — nothing an operator already typed is lost.
    #[test]
    fn a_pre_x24_project_migrates_inline_actors_into_the_library_on_load() {
        let path = temp_path("legacy-inline-actor.mictrace");
        fs::write(
            &path,
            r#"{"patch":{"entries":[]},"channels":[
                {"id":1,"name":"Lav 12","actor":{"name":"Anna","role":"Lead",
                 "photo":"actors/anna.jpg","pronouns":"she/her"}},
                {"id":2,"name":"Lav 13","actor":{"name":"Bo","role":"Ensemble"}}
            ]}"#,
        )
        .expect("write legacy json");

        let loaded = Project::load(&path).expect("load");
        assert_eq!(loaded.actor_library.actors.len(), 2);
        let anna = loaded
            .actor_library
            .profile_for(loaded.channels[0].actor_link)
            .expect("channel 1 linked");
        assert_eq!(anna.name, "Anna");
        assert_eq!(anna.photo.as_deref(), Some("actors/anna.jpg"));
        assert_eq!(anna.pronouns.as_deref(), Some("she/her"));
        assert_eq!(
            loaded
                .actor_library
                .profile_for(loaded.channels[1].actor_link)
                .map(|p| p.name.as_str()),
            Some("Bo")
        );
        // Drained, so the next save writes the library as the single source
        // of truth rather than leaving a second diverging copy behind.
        assert!(loaded.channels.iter().all(|c| c.legacy_actor.is_none()));
        let _ = fs::remove_file(&path);
    }

    /// Two channels carrying the same performer's name collapse to one
    /// library entry, both linking to it ([`Project::migrate`]'s own doc
    /// comment) — the M5.11 UI had no way to say "same actor, two packs"
    /// other than typing the name twice.
    #[test]
    fn migrate_de_duplicates_inline_actors_sharing_a_name() {
        use crate::actor::ActorProfile;

        let mut project = Project::default();
        for (id, name) in [(1u16, "Lav 12"), (2, "Lav 13")] {
            project.channels.push(ChannelEntry {
                id,
                name: name.into(),
                legacy_actor: Some(ActorProfile::new("anna  ", "Lead")),
                ..Default::default()
            });
        }

        project.migrate();

        assert_eq!(project.actor_library.actors.len(), 1);
        let linked: Vec<_> = project.channels.iter().map(|c| c.actor_link).collect();
        assert_eq!(linked, vec![Some(0), Some(0)]);
    }

    /// ...but a *blank*-named profile always gets its own entry: "" is no
    /// evidence that two role- or photo-only cards describe one person.
    #[test]
    fn migrate_keeps_nameless_inline_actors_distinct() {
        use crate::actor::ActorProfile;

        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            legacy_actor: Some(ActorProfile::new("", "Swing")),
            ..Default::default()
        });
        project.channels.push(ChannelEntry {
            id: 2,
            legacy_actor: Some(ActorProfile::new("", "Understudy")),
            ..Default::default()
        });

        project.migrate();

        assert_eq!(project.actor_library.actors.len(), 2);
        assert_eq!(project.channels[0].actor_link, Some(0));
        assert_eq!(project.channels[1].actor_link, Some(1));
    }

    /// An all-default inline profile (every field cleared from M5.11's edit
    /// modal without removing the actor outright) carries no identity worth
    /// migrating — it must not seed a blank library row.
    #[test]
    fn migrate_drops_an_all_default_inline_actor() {
        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            legacy_actor: Some(crate::actor::ActorProfile::default()),
            ..Default::default()
        });

        project.migrate();

        assert!(project.actor_library.actors.is_empty());
        assert_eq!(project.channels[0].actor_link, None);
    }

    /// [`Project::migrate`] is idempotent — a second call (a re-save, or a
    /// load path that ends up invoking it twice) must not duplicate the
    /// library or re-point any link.
    #[test]
    fn migrate_is_idempotent() {
        use crate::actor::ActorProfile;

        let mut project = Project::default();
        project.channels.push(ChannelEntry {
            id: 1,
            legacy_actor: Some(ActorProfile::new("Anna", "Lead")),
            ..Default::default()
        });

        project.migrate();
        let once = project.clone();
        project.migrate();

        assert_eq!(project, once);
        assert_eq!(project.actor_library.actors.len(), 1);
    }

    /// Removing an actor clears every link pointing at it, so a removal can
    /// never leave a channel holding a dangling id
    /// ([`Project::remove_actor`]).
    #[test]
    fn remove_actor_clears_the_channels_that_linked_to_it() {
        use crate::actor::ActorProfile;

        let mut project = Project::default();
        let anna = project.actor_library.add(ActorProfile::new("Anna", "Lead"));
        let bo = project.actor_library.add(ActorProfile::new("Bo", "Swing"));
        project.channels.push(ChannelEntry {
            id: 1,
            actor_link: Some(anna),
            ..Default::default()
        });
        project.channels.push(ChannelEntry {
            id: 2,
            actor_link: Some(bo),
            ..Default::default()
        });

        project.remove_actor(anna);

        assert_eq!(project.channels[0].actor_link, None);
        assert_eq!(project.channels[1].actor_link, Some(bo));
        assert_eq!(project.actor_library.actors.len(), 1);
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
            actor_link: None,
            legacy_actor: None,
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
            actor_link: None,
            legacy_actor: None,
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
            actor_link: None,
            legacy_actor: None,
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
            actor_link: None,
            legacy_actor: None,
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
    fn autosave_pending_reads_back_and_clear_disarms() {
        let mut autosave = Autosave::with_debounce(Duration::from_secs(2));
        assert!(!autosave.is_pending());
        let t0 = Instant::now();
        autosave.mark_dirty_at(t0);
        assert!(autosave.is_pending());
        autosave.clear();
        assert!(!autosave.is_pending());
        assert!(
            !autosave.should_save_at(t0 + Duration::from_secs(3)),
            "a cleared pending change must not fire"
        );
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
