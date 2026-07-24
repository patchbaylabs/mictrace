//! Actor identity bound to a channel (spec/04-data-model.md §4.1's
//! `ActorProfile`, spec/05-desktop-ui.md §5.2's headshot + "Edit actor…"
//! card context menu, TODO M5.11).
//!
//! > `ActorProfile`: `{ name, photo: Option<PathBuf /* copied into project
//! > dir */>, role, pronouns?, notes: Vec<NotebookEntryId> }`. The timeline
//! > window header renders photo + name + latest note. (spec/04 §4.1)
//!
//! `photo` is a path **relative to the project directory** (spec/04 §4.6:
//! "actor photos live beside [the project file]") — never an absolute path,
//! so a saved project folder stays portable across machines/drives/OSes.
//! Actually copying an operator-picked source file into that directory is a
//! filesystem operation with no place in this `no_std`-friendly, I/O-free
//! core crate (AGENTS.md's dependency-light rule for `mictrace-engine`
//! doesn't apply to `mictrace-core`, but the same "no I/O here" discipline
//! this crate already follows elsewhere does) — `mictrace-desktop`'s
//! `actor_photo` module does the actual copy and hands this struct back
//! just the resulting relative path.

use serde::{Deserialize, Serialize};

use crate::marked_events::NotebookEntryId;

/// spec/04 §4.1's `ActorProfile`. `notes` back-references entries in
/// `crate::project::Project::notebook` the same way
/// `crate::mic_inventory::MicAsset::notes` does for mic-asset-scoped notes —
/// populated by `crate::notebook::Notebook::add_manual`/`add_auto` whenever
/// an entry targets this actor's channel, never written to directly.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActorProfile {
    pub name: String,
    pub role: String,
    /// Relative to the project directory — see this module's doc comment.
    /// `None` until a headshot has been uploaded.
    #[serde(default)]
    pub photo: Option<String>,
    #[serde(default)]
    pub pronouns: Option<String>,
    #[serde(default)]
    pub notes: Vec<NotebookEntryId>,
}

impl ActorProfile {
    pub fn new(name: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            role: role.into(),
            photo: None,
            pronouns: None,
            notes: Vec::new(),
        }
    }

    /// True when every editable field is at its default — the card grid
    /// (spec/05 §5.2) uses this to decide "show the initials placeholder"
    /// vs. "this channel has a real actor bound" without a separate
    /// `Option<ActorProfile>` on top of an already-empty one lingering
    /// after the operator clears every field from the edit dialog rather
    /// than removing the actor outright.
    pub fn is_empty(&self) -> bool {
        self.name.is_empty()
            && self.role.is_empty()
            && self.photo.is_none()
            && self.pronouns.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_sets_name_and_role_leaving_everything_else_at_its_default() {
        let actor = ActorProfile::new("Anna", "Lead");
        assert_eq!(actor.name, "Anna");
        assert_eq!(actor.role, "Lead");
        assert_eq!(actor.photo, None);
        assert_eq!(actor.pronouns, None);
        assert!(actor.notes.is_empty());
    }

    #[test]
    fn is_empty_is_true_only_for_the_all_default_profile() {
        assert!(ActorProfile::default().is_empty());
        assert!(!ActorProfile::new("Anna", "").is_empty());
        assert!(!ActorProfile::new("", "Lead").is_empty());

        let with_photo = ActorProfile {
            photo: Some("actors/anna.jpg".into()),
            ..Default::default()
        };
        assert!(!with_photo.is_empty());

        let with_pronouns = ActorProfile {
            pronouns: Some("she/her".into()),
            ..Default::default()
        };
        assert!(!with_pronouns.is_empty());
    }

    /// A profile with only `notes` populated (an auto-note landed before the
    /// operator ever typed a name) still counts as "empty" for placeholder
    /// purposes — `notes` isn't operator-entered identity, just a backlink.
    #[test]
    fn is_empty_ignores_notes() {
        let mut actor = ActorProfile::default();
        actor.notes.push(1);
        assert!(actor.is_empty());
    }

    #[test]
    fn serde_round_trips() {
        let actor = ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: Some("she/her".into()),
            notes: vec![1, 2, 3],
        };
        let json = serde_json::to_string(&actor).expect("serialize");
        let loaded: ActorProfile = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(actor, loaded);
    }

    /// A profile saved before `pronouns`/`notes` existed (or before this
    /// task at all) must still load — same `#[serde(default)]` back-compat
    /// convention `crate::project::ChannelEntry::mic_link`/`mic_check`
    /// already established (that struct's own doc comments).
    #[test]
    fn legacy_json_without_pronouns_or_notes_loads_with_defaults() {
        let loaded: ActorProfile =
            serde_json::from_str(r#"{"name":"Anna","role":"Lead","photo":null}"#)
                .expect("deserialize legacy shape");
        assert_eq!(loaded.name, "Anna");
        assert_eq!(loaded.pronouns, None);
        assert!(loaded.notes.is_empty());
    }
}
