//! Actor identity and the project-level **Actor Library** (spec/04-data-model.md
//! §4.1's `ActorProfile`/`ActorLibrary`, spec/05-desktop-ui.md §5.11's Actor
//! Library window, TODO M5.11 + X.31).
//!
//! > `ActorProfile`: `{ name, photo: Option<PathBuf /* copied into project
//! > dir */>, role, pronouns?, notes: Vec<NotebookEntryId> }`. The timeline
//! > window header renders photo + name + latest note. (spec/04 §4.1)
//!
//! ## Library, not per-channel copies (X.31)
//!
//! M5.11 landed `ActorProfile` embedded directly on each channel
//! (`crate::project::ChannelEntry`'s then-`actor` field), which made a cast
//! a set of disconnected per-channel copies: re-patching a performer to a
//! different pack meant retyping name/role/pronouns and re-uploading the
//! headshot. X.31 replaces that with the same library-plus-link shape
//! `crate::mic_inventory::MicInventory` + `ChannelEntry::mic_link` already
//! established — [`ActorLibrary`] holds each person exactly once, and
//! `ChannelEntry::actor_link` points into it. Existing projects migrate
//! automatically on load (`crate::project::Project::migrate`).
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
use crate::patch::ChannelId;
use crate::project::ChannelEntry;

/// Library-scoped actor identity (spec/04 §4.1's `ActorLibrary`), the
/// target of `crate::project::ChannelEntry::actor_link` — same role
/// `crate::mic_inventory::MicAssetId` plays for `mic_link`.
pub type ActorId = u32;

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

/// One library row: a stable [`ActorId`] plus the profile itself. The id
/// lives on the wrapper rather than inside [`ActorProfile`] so the profile
/// stays exactly the payload `crate::wire::actor_profile_to_proto` already
/// mirrors — a channel snapshot carries *what to render*, never a
/// library-local id a client has no table to resolve.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActorEntry {
    pub id: ActorId,
    pub profile: ActorProfile,
}

/// spec/04 §4.1's `Project ├─ ActorLibrary`: the show's cast, each person
/// held once. Deliberately the same shape/API as
/// `crate::mic_inventory::MicInventory` (that type's own doc comments cover
/// the `next_id` max+1 convention and why it isn't a tracked counter) —
/// this is the second instance of the library-plus-link pattern, not a new
/// one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActorLibrary {
    pub actors: Vec<ActorEntry>,
}

impl ActorLibrary {
    pub fn get(&self, id: ActorId) -> Option<&ActorEntry> {
        self.actors.iter().find(|a| a.id == id)
    }

    pub fn get_mut(&mut self, id: ActorId) -> Option<&mut ActorEntry> {
        self.actors.iter_mut().find(|a| a.id == id)
    }

    /// One past the highest existing id, or `0` for an empty library —
    /// computed fresh rather than tracked, since actors can be removed
    /// (`crate::mic_inventory::MicInventory::next_id`'s own rationale).
    pub fn next_id(&self) -> ActorId {
        self.actors.iter().map(|a| a.id).max().map_or(0, |m| m + 1)
    }

    /// Creates and appends a new actor, returning its freshly assigned id.
    pub fn add(&mut self, profile: ActorProfile) -> ActorId {
        let id = self.next_id();
        self.actors.push(ActorEntry { id, profile });
        id
    }

    /// Drops an actor. Callers holding channels must clear any
    /// `actor_link` pointing at `id` themselves — [`unlink_actor`] does
    /// exactly that, and `crate::project::Project::remove_actor` pairs the
    /// two so a removal can't leave a dangling link behind.
    pub fn remove(&mut self, id: ActorId) {
        self.actors.retain(|a| a.id != id);
    }

    /// The profile a channel's `actor_link` resolves to, or `None` for an
    /// unlinked channel (**or** a link pointing at a since-removed actor —
    /// a dangling link renders as "no actor" rather than panicking, the
    /// same forgiving resolution `crate::groups::group_for_channel` uses
    /// for membership).
    pub fn profile_for(&self, link: Option<ActorId>) -> Option<&ActorProfile> {
        link.and_then(|id| self.get(id)).map(|entry| &entry.profile)
    }

    /// The library entry whose name matches `name` case-insensitively
    /// after trimming, if any — the de-duplication key
    /// `crate::project::Project::migrate` uses when folding M5.11's
    /// per-channel profiles into the library. An empty/whitespace-only
    /// `name` never matches (see that method's doc comment for why
    /// nameless profiles must stay distinct).
    pub fn find_by_name(&self, name: &str) -> Option<&ActorEntry> {
        let needle = name.trim();
        if needle.is_empty() {
            return None;
        }
        self.actors
            .iter()
            .find(|a| a.profile.name.trim().eq_ignore_ascii_case(needle))
    }
}

/// Links `actor` to channel `to`, marking it `spare` or not — spec/04 §4.1's
/// assignment rules in one place so the Actor Library window and any future
/// caller can't drift apart:
///
/// - a **channel** holds at most one actor — falls out of `actor_link`
///   being a single field, so linking over an occupied channel displaces
///   its previous occupant (their other channels are untouched);
/// - an **actor** may be linked from any number of channels (primary,
///   backup, dual). Linking *adds*; it never clears the actor's other
///   channels.
///
/// An unknown channel id is ignored rather than panicking (a show resized
/// down via Settings→Audio's active-channel limit while the library still
/// remembers the old binding).
pub fn link_actor(channels: &mut [ChannelEntry], actor: ActorId, to: ChannelId, spare: bool) {
    if let Some(channel) = channels.iter_mut().find(|c| c.id == to) {
        channel.actor_link = Some(actor);
        channel.spare = spare;
    }
}

/// Clears every `actor_link` pointing at `actor` (and the `spare` flag that
/// only means something alongside it) — the channel-side half of removing a
/// library entry (see [`ActorLibrary::remove`]).
pub fn unlink_actor(channels: &mut [ChannelEntry], actor: ActorId) {
    for channel in channels.iter_mut() {
        if channel.actor_link == Some(actor) {
            channel.actor_link = None;
            channel.spare = false;
        }
    }
}

/// Replaces `actor`'s whole channel set with `to` (`(channel, spare)`
/// pairs): the Actor Library's Save commit for one row.
pub fn set_actor_channels(channels: &mut [ChannelEntry], actor: ActorId, to: &[(ChannelId, bool)]) {
    unlink_actor(channels, actor);
    for &(channel, spare) in to {
        link_actor(channels, actor, channel, spare);
    }
}

/// Every channel `actor` is on as `(channel, spare)`, non-spare first and
/// then spares, each in channel-id order (spec/04 §4.1's listing order) —
/// the inverse lookup the Actor Library's per-actor channel list renders.
pub fn channels_for_actor(channels: &[ChannelEntry], actor: ActorId) -> Vec<(ChannelId, bool)> {
    let mut out: Vec<(ChannelId, bool)> = channels
        .iter()
        .filter(|c| c.actor_link == Some(actor))
        .map(|c| (c.id, c.spare))
        .collect();
    out.sort_by_key(|&(id, spare)| (spare, id));
    out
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

    // --- ActorLibrary (X.31) ------------------------------------------

    fn channel(id: ChannelId) -> ChannelEntry {
        ChannelEntry {
            id,
            name: format!("Lav {id}"),
            ..Default::default()
        }
    }

    #[test]
    fn add_assigns_sequential_ids_starting_at_zero() {
        let mut library = ActorLibrary::default();
        assert_eq!(library.next_id(), 0);
        let anna = library.add(ActorProfile::new("Anna", "Lead"));
        let bo = library.add(ActorProfile::new("Bo", "Swing"));
        assert_eq!((anna, bo), (0, 1));
        assert_eq!(
            library.get(anna).map(|a| a.profile.name.as_str()),
            Some("Anna")
        );
    }

    /// Ids are max+1 over what's *still there*, so removing the
    /// highest-numbered actor does hand its id to the next one added —
    /// inherited deliberately from `MicInventory::next_id` rather than
    /// tracked as a monotonic counter. Safe here because removal goes
    /// through `crate::project::Project::remove_actor`, which clears every
    /// link to the departing actor in the same step, so no surviving
    /// `actor_link` can be left pointing at a reused id.
    #[test]
    fn next_id_reuses_the_top_id_after_a_removal() {
        let mut library = ActorLibrary::default();
        library.add(ActorProfile::new("Anna", "Lead"));
        let bo = library.add(ActorProfile::new("Bo", "Swing"));
        library.remove(bo);
        assert_eq!(library.next_id(), 1);

        // Removing from the middle leaves the high-water mark alone.
        let cy = library.add(ActorProfile::new("Cy", "Ensemble"));
        library.remove(0);
        assert_eq!(cy, 1);
        assert_eq!(library.next_id(), 2);
    }

    #[test]
    fn profile_for_resolves_a_link_and_tolerates_a_dangling_one() {
        let mut library = ActorLibrary::default();
        let anna = library.add(ActorProfile::new("Anna", "Lead"));

        assert_eq!(
            library.profile_for(Some(anna)).map(|p| p.name.as_str()),
            Some("Anna")
        );
        assert_eq!(library.profile_for(None), None);
        assert_eq!(library.profile_for(Some(99)), None);
    }

    #[test]
    fn find_by_name_ignores_case_and_surrounding_whitespace() {
        let mut library = ActorLibrary::default();
        let anna = library.add(ActorProfile::new("Anna Reyes", "Lead"));

        assert_eq!(
            library.find_by_name("  anna reyes ").map(|a| a.id),
            Some(anna)
        );
        assert_eq!(library.find_by_name("Bo"), None);
    }

    /// A blank needle must never match, even against a blank-named entry —
    /// otherwise every nameless profile would collapse into the first one
    /// (`crate::project::Project::migrate`'s de-dup rule).
    #[test]
    fn find_by_name_never_matches_a_blank_name() {
        let mut library = ActorLibrary::default();
        library.add(ActorProfile::new("", "Swing"));
        assert!(library.find_by_name("").is_none());
        assert!(library.find_by_name("   ").is_none());
    }

    #[test]
    fn link_actor_binds_the_target_channel() {
        let mut channels = vec![channel(1), channel(2)];
        link_actor(&mut channels, 7, 2, false);
        assert_eq!(channels[0].actor_link, None);
        assert_eq!(channels[1].actor_link, Some(7));
        assert_eq!(channels_for_actor(&channels, 7), vec![(2, false)]);
    }

    /// spec/04 §4.1: linking *adds* — an actor can be on a primary and a
    /// spare channel at once.
    #[test]
    fn an_actor_can_be_linked_from_several_channels() {
        let mut channels = vec![channel(1), channel(2), channel(3)];
        link_actor(&mut channels, 7, 1, false);
        link_actor(&mut channels, 7, 3, true);

        assert_eq!(channels[0].actor_link, Some(7));
        assert_eq!(channels[1].actor_link, None);
        assert_eq!(channels[2].actor_link, Some(7));
        assert!(channels[2].spare);
        assert!(!channels[0].spare);
    }

    #[test]
    fn channels_for_actor_lists_non_spares_first_then_spares_by_id() {
        let mut channels = vec![channel(1), channel(2), channel(3), channel(4)];
        link_actor(&mut channels, 7, 1, true);
        link_actor(&mut channels, 7, 2, false);
        link_actor(&mut channels, 7, 4, false);
        link_actor(&mut channels, 7, 3, true);

        assert_eq!(
            channels_for_actor(&channels, 7),
            vec![(2, false), (4, false), (1, true), (3, true)]
        );
    }

    /// A channel holds at most one actor, so binding a second one to an
    /// occupied channel displaces the first from *that channel only*.
    #[test]
    fn linking_a_second_actor_to_an_occupied_channel_displaces_only_that_link() {
        let mut channels = vec![channel(1), channel(2)];
        link_actor(&mut channels, 7, 1, false);
        link_actor(&mut channels, 7, 2, true);
        link_actor(&mut channels, 8, 1, false);

        assert_eq!(channels[0].actor_link, Some(8));
        assert_eq!(channels_for_actor(&channels, 7), vec![(2, true)]);
    }

    /// Displacing an occupant takes the slot over completely: the new
    /// actor's flag wins, so a displaced spare doesn't leave its flag behind.
    #[test]
    fn linking_over_a_spare_channel_takes_the_new_flag() {
        let mut channels = vec![channel(1)];
        link_actor(&mut channels, 7, 1, true);
        link_actor(&mut channels, 8, 1, false);
        assert!(!channels[0].spare);
    }

    #[test]
    fn unlink_actor_clears_every_link_and_spare_flag_without_touching_others() {
        let mut channels = vec![channel(1), channel(2), channel(3)];
        link_actor(&mut channels, 7, 1, false);
        link_actor(&mut channels, 7, 2, true);
        link_actor(&mut channels, 8, 3, true);

        unlink_actor(&mut channels, 7);

        assert_eq!(channels[0].actor_link, None);
        assert_eq!(channels[1].actor_link, None);
        assert!(!channels[1].spare, "spare is meaningless without a link");
        assert_eq!(channels[2].actor_link, Some(8));
        assert!(channels[2].spare);
    }

    #[test]
    fn set_actor_channels_replaces_the_whole_set() {
        let mut channels = vec![channel(1), channel(2), channel(3)];
        link_actor(&mut channels, 7, 1, false);
        link_actor(&mut channels, 7, 2, true);

        set_actor_channels(&mut channels, 7, &[(2, false), (3, true)]);

        assert_eq!(
            channels_for_actor(&channels, 7),
            vec![(2, false), (3, true)]
        );
        assert_eq!(channels[0].actor_link, None);
    }

    /// An unknown channel id (a show resized down) is ignored, not a panic.
    #[test]
    fn linking_an_unknown_channel_is_a_no_op() {
        let mut channels = vec![channel(1)];
        link_actor(&mut channels, 7, 99, false);
        assert_eq!(channels[0].actor_link, None);
        assert!(channels_for_actor(&channels, 7).is_empty());
    }

    #[test]
    fn library_serde_round_trips() {
        let mut library = ActorLibrary::default();
        library.add(ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: Some("she/her".into()),
            notes: vec![1],
        });
        let json = serde_json::to_string(&library).expect("serialize");
        let loaded: ActorLibrary = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(library, loaded);
    }
}
