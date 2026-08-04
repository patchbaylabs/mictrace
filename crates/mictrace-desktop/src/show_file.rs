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

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use mictrace_core::alerts::AlertThresholds;
use mictrace_core::groups::GroupId;
use mictrace_core::project::{Project, ProjectError};
use serde::{Deserialize, Serialize};

use crate::alerts_panel::AlertSoundSettings;
use crate::card_photo::AppearanceSettings;
use crate::network_settings::ListenSettings;
use crate::settings::AudioSettings;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShowFile {
    #[serde(flatten)]
    pub project: Project,
    #[serde(default)]
    pub audio_settings: AudioSettings,
    #[serde(default)]
    pub alert_thresholds: AlertThresholds,
    /// Settings→Alerts' per-group override matrix (spec/05 §5.9, spec/04
    /// §4.1's group leg) — absent groups use `alert_thresholds`. Keyed by
    /// `GroupId`; an entry whose group no longer exists is harmless (the
    /// resolver only ever looks up live group ids) but the app prunes on
    /// group removal anyway.
    #[serde(default)]
    pub alert_group_overrides: HashMap<GroupId, AlertThresholds>,
    #[serde(default)]
    pub alert_sound_settings: AlertSoundSettings,
    /// Settings→Network's "Listen on" interface picker
    /// (`network_settings::ListenSettings`'s doc comment covers why this
    /// machine-specific setting is still persisted here, matching
    /// `audio_settings`).
    #[serde(default)]
    pub network_listen: ListenSettings,
    /// Settings→Appearance's card photo style + global opacity (spec/05
    /// §5.2/§5.9, TODO M5.12) -- `AppearanceSettings`'s own doc comment
    /// covers why a "global" setting still persists per-show rather than
    /// in a separate per-machine config this codebase doesn't have.
    #[serde(default)]
    pub appearance_settings: AppearanceSettings,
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
///
/// **Test isolation**: under `cfg(test)` this points at a per-process temp
/// file instead of the real home-directory one. Without that, constructing a
/// `MictraceApp` in a test silently loads whatever show the developer (or a
/// CI runner) last had open and renders it — so the suite's result depended
/// on machine state outside the repo. That is not hypothetical: a real
/// 1737x3088 headshot in a locally-opened show panicked
/// `egui::Context::load_texture` inside an unrelated widget-id test. The
/// underlying crash was worth fixing on its own merits
/// (`card_photo::MAX_TEXTURE_SIDE`), but a test should never have been
/// reading that file in the first place. Keyed on the pid so parallel test
/// binaries can't collide, and never cleaned up — it's a few bytes in the
/// system temp dir, same throwaway convention this crate's other tests use
/// for their scratch paths.
#[cfg(test)]
fn last_show_pointer_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "mictrace-test-{}-last-show-path",
        std::process::id()
    ))
}

#[cfg(not(test))]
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

/// Where the "recent shows" list lives — a sibling of
/// [`last_show_pointer_path`], one path per line, most-recently-used first.
/// Unlike the single last-show pointer (silently reopened at launch), this
/// backs the first-run setup wizard's Load screen (spec/05 §5.13, TODO
/// X.48): a technician setting up a *second* machine for the same show, or
/// resuming after starting a fresh one by mistake, needs to pick from more
/// than just "the one show that happened to be open last".
///
/// Same `cfg(test)` redirection convention as [`last_show_pointer_path`],
/// for the identical reason: a test constructing an app must never read
/// (or, worse, silently share and mutate) whatever real recents list
/// happens to exist in the developer's or CI runner's home directory.
#[cfg(test)]
fn recent_shows_pointer_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "mictrace-test-{}-recent-show-paths",
        std::process::id()
    ))
}

#[cfg(not(test))]
fn recent_shows_pointer_path() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".mictrace")
        .join("recent_show_paths")
}

/// How many recent shows the Load screen offers — enough to cover "the last
/// few productions on this machine" without the list scrolling off a
/// 760px-tall wizard screen.
const MAX_RECENT_SHOWS: usize = 8;

/// The pure MRU-insert-dedupe-cap logic, split from [`remember_recent_show_path`]
/// so it's testable against an explicit `existing` list rather than the real
/// (or even the `cfg(test)`-redirected) pointer file — `cargo test` runs
/// tests in the same binary concurrently by default, and every test in this
/// module would otherwise be reading/writing the identical fixed per-process
/// path, exactly the flake `last_show_pointer_path`'s doc comment already
/// warns a shared fixed path invites (this one just has more than one caller
/// per process, unlike the last-show pointer, which no existing test
/// round-trips).
fn insert_recent(existing: &[PathBuf], path: &Path) -> Vec<PathBuf> {
    let mut recents: Vec<PathBuf> = existing.iter().filter(|p| *p != path).cloned().collect();
    recents.insert(0, path.to_path_buf());
    recents.truncate(MAX_RECENT_SHOWS);
    recents
}

fn recent_show_paths_at(pointer: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(pointer) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .take(MAX_RECENT_SHOWS)
        .collect()
}

fn remember_recent_show_path_at(pointer: &Path, path: &Path) {
    let recents = insert_recent(&recent_show_paths_at(pointer), path);
    if let Some(dir) = pointer.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let text = recents
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let _ = fs::write(pointer, text);
}

/// Records `path` as the most-recently-used show on this machine, called
/// everywhere [`remember_last_show_path`] is (`app.rs`'s `write_show_to`/
/// `load_show_from_path`) — best-effort, same "a failure here just means a
/// worse Load-screen list, never a user-facing error" contract as the
/// last-show pointer.
pub fn remember_recent_show_path(path: &Path) {
    remember_recent_show_path_at(&recent_shows_pointer_path(), path);
}

/// The recent-shows list, most-recently-used first, capped at
/// [`MAX_RECENT_SHOWS`]. Does **not** filter out paths whose file no longer
/// exists — the first-run wizard's Load screen does that itself once it has
/// tried (and possibly failed) to read each one, since "gone" and "corrupt"
/// want the same treatment there (skip the row) but this function has no
/// business deciding that on the caller's behalf.
pub fn recent_show_paths() -> Vec<PathBuf> {
    recent_show_paths_at(&recent_shows_pointer_path())
}

// --- Show bundles ----------------------------------------------------------

/// A saved show is a **folder**, not a loose file: saving as "Tuesday
/// Rehearsal" produces
///
/// ```text
/// Tuesday Rehearsal/
///   Tuesday Rehearsal.mictrace
///   Tuesday Rehearsal.mictrace.bak   (after the second save)
///   actors/                          (headshot uploads, spec/04 §4.6)
/// ```
///
/// Headshots are stored relative to the show file's own directory
/// (`actor_photo::copy_into_project_dir`), so before this the `actors/`
/// folder and the `.bak` landed as loose siblings in whatever directory the
/// operator picked — littering a Desktop, and making a show impossible to
/// move or hand off in one piece. With the bundle, the directory *is* the
/// show: copy it to a USB stick and every headshot goes with it.
///
/// The name comes from whatever the operator typed into the macOS save
/// panel, which is the one thing they actually chose.
///
/// Returns the path of the `.mictrace` file *inside* the bundle. `None` only
/// for a path with no file name or non-UTF-8 components.
pub fn bundle_show_path(picked: &Path) -> Option<PathBuf> {
    let name = bundle_name(picked)?;
    let parent = picked.parent()?;
    // Re-saving over an existing show: the operator navigated into the
    // bundle and picked the file already in it, so the enclosing folder is
    // the bundle. Nesting another `Tuesday Rehearsal/` inside it would
    // orphan the `actors/` folder that's already there.
    if parent.file_name().and_then(|n| n.to_str()) == Some(name.as_str()) {
        return Some(parent.join(format!("{name}.mictrace")));
    }
    Some(parent.join(&name).join(format!("{name}.mictrace")))
}

/// The bundle's name, from whatever the save panel handed back.
///
/// Only a literal `.mictrace` extension is stripped. A show called
/// "Act 1.2" typed without an extension arrives as a path whose `extension()`
/// is `"2"` — treating that as an extension would silently save it as
/// "Act 1", so anything else is kept as part of the name.
fn bundle_name(picked: &Path) -> Option<String> {
    let file_name = picked.file_name()?.to_str()?;
    match picked.extension().and_then(|e| e.to_str()) {
        Some("mictrace") => Some(picked.file_stem()?.to_str()?.to_string()),
        _ => Some(file_name.to_string()),
    }
}

/// Creates the bundle directory for `show_path` (as returned by
/// [`bundle_show_path`]) along with its `actors/` subdirectory, so the
/// folder has the shape above from the very first save rather than growing
/// `actors/` only once a headshot happens to be uploaded. Existing
/// directories are left alone — re-saving over a show is not an error.
pub fn create_bundle_dirs(show_path: &Path) -> std::io::Result<()> {
    let dir = show_path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "show path has no parent directory",
        )
    })?;
    // `create_dir_all` on the nested path makes both levels in one call.
    fs::create_dir_all(dir.join(crate::actor_photo::ACTORS_DIR))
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

    /// The core of the bundle rule: whatever the operator typed becomes a
    /// folder, and the show file sits inside it under the same name.
    #[test]
    fn a_picked_name_becomes_a_folder_holding_the_show_file() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Tuesday Rehearsal.mictrace")),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            ))
        );
    }

    /// macOS may hand back the typed name with no extension at all — same
    /// bundle either way.
    #[test]
    fn a_name_without_an_extension_produces_the_same_bundle() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Tuesday Rehearsal")),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            ))
        );
    }

    /// Re-saving over an existing show must not nest a second bundle inside
    /// the first — that would orphan the `actors/` folder already sitting
    /// beside the original file.
    #[test]
    fn saving_into_an_existing_bundle_does_not_nest_another_one() {
        assert_eq!(
            bundle_show_path(Path::new(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            )),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Tuesday Rehearsal.mictrace"
            ))
        );
    }

    /// ...but a *differently* named show saved inside another show's folder
    /// still gets its own bundle — the no-nest rule keys on the names
    /// matching, not merely on being inside some folder.
    #[test]
    fn a_differently_named_show_still_gets_its_own_bundle() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Tuesday Rehearsal/Wednesday.mictrace")),
            Some(PathBuf::from(
                "/shows/Tuesday Rehearsal/Wednesday/Wednesday.mictrace"
            ))
        );
    }

    /// Only a literal `.mictrace` extension is stripped: "Act 1.2" typed
    /// without one must not be truncated to "Act 1"
    /// ([`bundle_name`]'s doc comment).
    #[test]
    fn a_dotted_name_is_not_mistaken_for_an_extension() {
        assert_eq!(
            bundle_show_path(Path::new("/shows/Act 1.2")),
            Some(PathBuf::from("/shows/Act 1.2/Act 1.2.mictrace"))
        );
        assert_eq!(
            bundle_show_path(Path::new("/shows/Act 1.2.mictrace")),
            Some(PathBuf::from("/shows/Act 1.2/Act 1.2.mictrace"))
        );
    }

    #[test]
    fn a_path_with_no_file_name_has_no_bundle() {
        assert_eq!(bundle_show_path(Path::new("/")), None);
    }

    /// The bundle is created with `actors/` already in it, so a saved show
    /// has the documented shape before any headshot is uploaded.
    #[test]
    fn creating_a_bundle_makes_the_actors_directory_too() {
        let root = temp_path("bundle-dirs");
        let show = bundle_show_path(&root.join("Tuesday Rehearsal")).expect("bundle path");

        create_bundle_dirs(&show).expect("create bundle");

        let dir = show.parent().expect("bundle dir");
        assert!(dir.is_dir(), "bundle folder must exist");
        assert!(dir.join("actors").is_dir(), "actors/ must exist");
        assert_eq!(
            show.file_name().and_then(|n| n.to_str()),
            Some("Tuesday Rehearsal.mictrace")
        );

        // Idempotent: re-saving over an existing show is not an error.
        create_bundle_dirs(&show).expect("second create");

        let _ = fs::remove_dir_all(&root);
    }

    /// A saved bundle holds its `.bak` inside the folder too, not loose
    /// beside it — the whole point is that the directory *is* the show.
    #[test]
    fn the_backup_rotates_inside_the_bundle() {
        let root = temp_path("bundle-bak");
        let show = bundle_show_path(&root.join("My Show")).expect("bundle path");
        create_bundle_dirs(&show).expect("create bundle");

        let file = ShowFile::default();
        file.save(&show).expect("first save");
        file.save(&show).expect("second save");

        let dir = show.parent().expect("bundle dir");
        assert!(dir.join("My Show.mictrace").is_file());
        assert!(dir.join("My Show.mictrace.bak").is_file());
        assert!(
            !root.join("My Show.mictrace.bak").exists(),
            "the .bak must not land outside the bundle"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Test isolation (`last_show_pointer_path`'s doc comment): the pointer
    /// a test reads/writes must live in the temp dir, never the developer's
    /// real home-directory one, or the suite's result depends on which show
    /// happened to be open last.
    #[test]
    fn the_last_show_pointer_is_isolated_from_the_real_one_in_tests() {
        let pointer = last_show_pointer_path();
        assert!(
            pointer.starts_with(std::env::temp_dir()),
            "test pointer escaped the temp dir: {}",
            pointer.display()
        );
        if let Some(home) = std::env::home_dir() {
            assert!(
                !pointer.starts_with(home.join(".mictrace")),
                "test pointer must never be the real one"
            );
        }
    }

    /// [`insert_recent`]'s core rule: a fresh path lands first.
    #[test]
    fn inserting_a_new_path_puts_it_first() {
        let existing = vec![PathBuf::from("/shows/a.mictrace")];
        let result = insert_recent(&existing, Path::new("/shows/b.mictrace"));
        assert_eq!(
            result,
            vec![
                PathBuf::from("/shows/b.mictrace"),
                PathBuf::from("/shows/a.mictrace"),
            ]
        );
    }

    /// Re-opening a show already in the list moves it to the front instead
    /// of appearing twice.
    #[test]
    fn inserting_an_existing_path_moves_it_to_front_without_duplicating() {
        let existing = vec![
            PathBuf::from("/shows/a.mictrace"),
            PathBuf::from("/shows/b.mictrace"),
        ];
        let result = insert_recent(&existing, Path::new("/shows/b.mictrace"));
        assert_eq!(
            result,
            vec![
                PathBuf::from("/shows/b.mictrace"),
                PathBuf::from("/shows/a.mictrace"),
            ]
        );
    }

    /// The list never grows past [`MAX_RECENT_SHOWS`] — the oldest entry
    /// falls off the end.
    #[test]
    fn the_recent_list_caps_at_the_maximum() {
        let existing: Vec<PathBuf> = (0..MAX_RECENT_SHOWS)
            .map(|i| PathBuf::from(format!("/shows/{i}.mictrace")))
            .collect();
        let result = insert_recent(&existing, Path::new("/shows/new.mictrace"));
        assert_eq!(result.len(), MAX_RECENT_SHOWS);
        assert_eq!(result[0], PathBuf::from("/shows/new.mictrace"));
        assert!(
            !result.contains(&PathBuf::from(format!(
                "/shows/{}.mictrace",
                MAX_RECENT_SHOWS - 1
            ))),
            "the oldest entry must have fallen off the cap"
        );
    }

    #[test]
    fn recent_show_paths_is_empty_when_no_pointer_file_exists() {
        let pointer = temp_path("recents-missing");
        assert_eq!(recent_show_paths_at(&pointer), Vec::<PathBuf>::new());
    }

    /// Full round trip through the pointer file itself (not just the pure
    /// `insert_recent` logic above), isolated to a per-test path so this
    /// can safely run concurrently with every other test in this binary.
    #[test]
    fn remembering_paths_round_trips_through_the_pointer_file_mru_first() {
        let pointer = temp_path("recents-round-trip");
        remember_recent_show_path_at(&pointer, Path::new("/shows/one.mictrace"));
        remember_recent_show_path_at(&pointer, Path::new("/shows/two.mictrace"));
        remember_recent_show_path_at(&pointer, Path::new("/shows/one.mictrace"));

        assert_eq!(
            recent_show_paths_at(&pointer),
            vec![
                PathBuf::from("/shows/one.mictrace"),
                PathBuf::from("/shows/two.mictrace"),
            ]
        );
        let _ = fs::remove_file(&pointer);
    }

    /// The `cfg(test)` pointer must live in the temp dir, never the
    /// developer's real `~/.mictrace/`, same reasoning as
    /// [`the_last_show_pointer_is_isolated_from_the_real_one_in_tests`].
    #[test]
    fn the_recent_shows_pointer_is_isolated_from_the_real_one_in_tests() {
        let pointer = recent_shows_pointer_path();
        assert!(
            pointer.starts_with(std::env::temp_dir()),
            "test pointer escaped the temp dir: {}",
            pointer.display()
        );
        if let Some(home) = std::env::home_dir() {
            assert!(
                !pointer.starts_with(home.join(".mictrace")),
                "test pointer must never be the real one"
            );
        }
    }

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
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            legacy_actor: None,
        });
        show.audio_settings.input_device = Some("Scarlett 18i20".into());
        show.alert_thresholds.fd_score = 42;
        show.alert_sound_settings.peak = crate::alerts_panel::SoundLevel::Off;
        show.appearance_settings.photo_style = crate::card_photo::PhotoStyle::FullBleed;
        show.appearance_settings.photo_opacity = 0.75;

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
        assert_eq!(loaded.appearance_settings, AppearanceSettings::default());
        let _ = fs::remove_file(&path);
    }

    /// End-to-end back-compat: a full show file written by a pre-rename
    /// build, exercising the old `scp`/`scp_score` names across every field
    /// and struct in the object graph at once (`AlertThresholds.scp_score`,
    /// `AlertSoundSettings.scp`, and a `marked_events` entry's embedded
    /// `FeatureSample.scp_score`) — the individual per-struct alias tests in
    /// `mictrace_core::alerts`/`marked_events` each cover one struct in
    /// isolation and would not have caught the `AlertSoundSettings.scp` gap
    /// this test was added to guard against, since a real show file nests
    /// all of these together.
    #[test]
    fn full_pre_rename_show_file_loads_with_old_names_mapped() {
        let path = temp_path("full-pre-rename.mictrace");
        let json = r#"{
            "patch": {"entries": []},
            "channels": [{"id": 1, "name": "Lav 12"}],
            "marked_events": [{
                "id": 1,
                "channel": 1,
                "mic": null,
                "range": {"start": 0, "end": 100},
                "class": null,
                "features": {"samples": [{
                    "at": 50,
                    "rms_db": -20.0,
                    "peak_db": -12.0,
                    "scp_score": 42.5,
                    "moisture": false,
                    "click_rate": 0.0,
                    "hf_ratio": 0.5,
                    "dropout": false,
                    "dc_offset": 0.0,
                    "mute_stuck": false,
                    "lf_thump": 0.0,
                    "click_low": 0.0,
                    "rattle": 0.0,
                    "env_ceiling": false
                }]},
                "author": "tech1",
                "at": 50,
                "note": null
            }],
            "alert_thresholds": {
                "peak_dbfs": -1.0,
                "scp_score": 42,
                "silence_dbfs": -60.0,
                "silence_hold_s": 10,
                "battery_min": 20,
                "rf_min_dbm": -85
            },
            "alert_sound_settings": {"peak": "Loud", "scp": "Soft", "silence": "Soft"}
        }"#;
        fs::write(&path, json).expect("write pre-rename json");

        let loaded = ShowFile::load(&path).expect("a full pre-rename show file must still load");
        assert_eq!(loaded.alert_thresholds.fd_score, 42);
        assert_eq!(
            loaded.alert_sound_settings.fd,
            crate::alerts_panel::SoundLevel::Soft
        );
        assert_eq!(
            loaded.project.marked_events[0].features.samples[0].fd_score,
            42.5
        );

        let _ = fs::remove_file(&path);
    }
}
