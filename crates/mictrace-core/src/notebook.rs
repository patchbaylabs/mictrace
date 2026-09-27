//! Notebook: entries tagged to Show/Channel/Actor, auto vs. manual, with
//! pure filter/search (spec/04-data-model.md §4.1's `Notebook` entity,
//! spec/05-desktop-ui.md §5.7, TODO M5.11).
//!
//! > Notebook: entries: `{ id, at, author, target: Channel|Actor|Show, text
//! > }` (spec/04 §4.1)
//!
//! > Sidebar tab + full pane. Reverse-chronological entries, each tagged to
//! > Show, Channel, or Actor; filter chips by tag. Entry composer: target
//! > picker + text, cmd-enter saves. Auto-entries (mic-check sessions,
//! > snapshot recalls, alert acks) render in a muted style, distinguishable
//! > from human notes. Search box filters live. (spec/05 §5.7)
//!
//! Four call sites create `auto: true` entries as of this task:
//! `crate::mic_inventory::mic_swap_note_text` (mic-asset link swaps, M5.7/
//! M5.8), `crate::groups::snapshot_recall_note_text` (M5.9),
//! `crate::mic_check::mic_check_complete_note_text` (M5.10), and the
//! maintenance advisories `crate::mic_inventory::evaluate_maintenance_
//! advisories` raises (spec/08 §8.4, "lands ... as an auto Notebook entry
//! only", spec/04 §4.3). Each of those four still owns its own *text*-
//! rendering function (kept, doc'd, and exercised by its own module's
//! tests, matching this codebase's small-pure-function convention) — this
//! module is only where the resulting text actually becomes a real,
//! persisted, filterable/searchable entry, through the single
//! [`Notebook::add_manual`]/[`Notebook::add_auto`] pair every manual
//! `[Add note]` click and every auto-note call site funnels through.

use serde::{Deserialize, Serialize};

use crate::marked_events::NotebookEntryId;
use crate::mic_inventory::MicAssetId;
use crate::patch::ChannelId;

/// spec/04 §4.1's target-id placeholder for `NoteTarget::Actor`.
/// `ActorProfile` (`crate::actor`) lives embedded directly on a channel
/// rather than in its own id-addressable table (spec/04 §4.1 lists it as a
/// `Channel` sub-field, not a top-level entity), so this exists purely so
/// `NoteTarget::Actor` has *some* stable handle to carry; today it is
/// always the bound channel's own id, matching `mictrace_proto::ActorId`'s
/// identical placeholder-until-a-real-table shape.
pub type ActorId = ChannelId;

/// spec/04 §4.1's `target: Channel | Actor | Show`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoteTarget {
    Show,
    Channel(ChannelId),
    Actor(ActorId),
}

/// One Notebook entry (spec/04 §4.1, spec/05 §5.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotebookEntry {
    pub id: NotebookEntryId,
    /// Sample time (spec/03 §3.5's universal timestamp) when a session is
    /// running; falls back to 0 for project-level state edits made with no
    /// session open, same "at reads 0 without a session's clock" precedent
    /// `mictrace-desktop`'s `dispatch_set_mic_check` already documents for
    /// `CheckState::Checked::at`.
    pub at: u64,
    pub author: String,
    pub text: String,
    pub tags: Vec<String>,
    /// spec/05 §5.7: "Auto-entries ... render in a muted style,
    /// distinguishable from human notes."
    pub auto: bool,
    pub target: NoteTarget,
    /// The mic asset this entry is *also* about, if any (spec/04 §4.7's
    /// `MicAsset::notes: Vec<NotebookEntryId>` back-reference) — distinct
    /// from `target`: a mic-swap note is about a *channel* event but a
    /// specific physical *mic*, and a maintenance advisory is about a mic
    /// with no channel at all (`target: NoteTarget::Show` for those).
    pub mic_asset: Option<MicAssetId>,
}

/// Author name stamped on every `auto: true` entry — never a real client
/// name (spec/04 §4.6's "server re-stamps `by`" precedent
/// `net::mic_check_commands::apply_set_mic_check` already established for
/// mic-check applies to auto-generated content too: nobody *typed* an auto
/// note, so no client name belongs on it).
pub const AUTO_AUTHOR: &str = "mictrace";

/// spec/04 §4.1's `Notebook` collection — entries plus a monotonic id
/// counter, persisted on `crate::project::Project` like every other entity
/// in this crate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Notebook {
    entries: Vec<NotebookEntry>,
    next_id: NotebookEntryId,
}

impl Notebook {
    pub fn entries(&self) -> &[NotebookEntry] {
        &self.entries
    }

    /// Reconstructs a notebook from its persisted entries
    /// (`crate::project`'s SQLite read path) — `next_id` is always
    /// re-derivable as one past the highest entry id since this type has no
    /// remove method (entries are append-only), so there is nothing to
    /// persist separately for the counter.
    pub(crate) fn from_entries(entries: Vec<NotebookEntry>) -> Self {
        let next_id = entries.iter().map(|e| e.id).max().map_or(0, |m| m + 1);
        Self { entries, next_id }
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        at: u64,
        author: String,
        text: String,
        tags: Vec<String>,
        auto: bool,
        target: NoteTarget,
        mic_asset: Option<MicAssetId>,
    ) -> NotebookEntryId {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(NotebookEntry {
            id,
            at,
            author,
            text,
            tags,
            auto,
            target,
            mic_asset,
        });
        id
    }

    /// A human-authored entry (`Command::AddNote`'s apply step, spec/03
    /// §3.3, spec/05 §5.7's entry composer / §5.3's Timeline `[Add note]`).
    pub fn add_manual(
        &mut self,
        at: u64,
        author: impl Into<String>,
        text: impl Into<String>,
        target: NoteTarget,
        tags: Vec<String>,
    ) -> NotebookEntryId {
        self.push(at, author.into(), text.into(), tags, false, target, None)
    }

    /// An automatic entry (this module's doc comment lists the four
    /// original call sites, all authored by [`AUTO_AUTHOR`] with no tags) —
    /// `auto: true`, rendered muted (spec/05 §5.7). `author`/`tags` are
    /// caller-supplied (widened for TODO M5.15's OSC bridge, spec/03 §3.8:
    /// an OSC-originated cue/note entry is stamped with the sending peer's
    /// `source` string, or `"osc"`, and the `cue` address's entries carry a
    /// `cue` tag) — every pre-existing call site simply passes
    /// [`AUTO_AUTHOR`]`.to_string()`/`Vec::new()`, unchanged in behavior.
    pub fn add_auto(
        &mut self,
        at: u64,
        author: impl Into<String>,
        text: impl Into<String>,
        tags: Vec<String>,
        target: NoteTarget,
        mic_asset: Option<MicAssetId>,
    ) -> NotebookEntryId {
        self.push(
            at,
            author.into(),
            text.into(),
            tags,
            true,
            target,
            mic_asset,
        )
    }
}

/// Pure filter predicate set for the Notebook window (spec/05 §5.7's "filter
/// chips by tag" + "Search box filters live"). Every field is optional;
/// `None` means "don't filter on this dimension." `text` matches as a
/// case-insensitive substring against `NotebookEntry::text`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NotebookFilter<'a> {
    pub tag: Option<&'a str>,
    pub auto: Option<bool>,
    pub channel: Option<ChannelId>,
    pub text: Option<&'a str>,
}

/// Applies [`NotebookFilter`] to `entries`, preserving input order (callers
/// that also want reverse-chronological order call
/// [`sorted_reverse_chronological`] first or after — the two are
/// independent, composable steps rather than one function that always does
/// both).
pub fn filter_entries<'a>(
    entries: &'a [NotebookEntry],
    filter: &NotebookFilter,
) -> Vec<&'a NotebookEntry> {
    entries
        .iter()
        .filter(|e| {
            if let Some(tag) = filter.tag {
                if !e.tags.iter().any(|t| t == tag) {
                    return false;
                }
            }
            if let Some(auto) = filter.auto {
                if e.auto != auto {
                    return false;
                }
            }
            if let Some(channel) = filter.channel {
                if e.target != NoteTarget::Channel(channel) {
                    return false;
                }
            }
            if let Some(text) = filter.text {
                if !text.is_empty() && !e.text.to_lowercase().contains(&text.to_lowercase()) {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// spec/05 §5.7: "Reverse-chronological entries." Ties (equal `at`, e.g. two
/// auto-entries stamped from the same sample-time edge) break by `id`
/// descending — newest-created-first — so ordering is fully deterministic
/// rather than depending on the input `Vec`'s incidental order.
pub fn sorted_reverse_chronological(entries: &[NotebookEntry]) -> Vec<&NotebookEntry> {
    let mut sorted: Vec<&NotebookEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| b.at.cmp(&a.at).then(b.id.cmp(&a.id)));
    sorted
}

/// Every distinct tag across `entries`, sorted — feeds the filter bar's tag
/// chips (spec/05 §5.7).
pub fn all_tags(entries: &[NotebookEntry]) -> Vec<String> {
    let mut tags: Vec<String> = entries
        .iter()
        .flat_map(|e| e.tags.iter().cloned())
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_manual_and_add_auto_assign_increasing_ids_and_set_auto_correctly() {
        let mut notebook = Notebook::default();
        let a = notebook.add_manual(
            100,
            "Cole",
            "buzzing on cue 12",
            NoteTarget::Channel(4),
            vec![],
        );
        let b = notebook.add_auto(
            200,
            AUTO_AUTHOR,
            "Mic check complete 18/18",
            Vec::new(),
            NoteTarget::Show,
            None,
        );
        assert!(b > a);
        assert_eq!(notebook.entries().len(), 2);
        assert!(!notebook.entries()[0].auto);
        assert_eq!(notebook.entries()[0].author, "Cole");
        assert!(notebook.entries()[1].auto);
        assert_eq!(notebook.entries()[1].author, AUTO_AUTHOR);
        assert!(notebook.entries()[1].tags.is_empty());
    }

    #[test]
    fn add_auto_carries_the_mic_asset_link() {
        let mut notebook = Notebook::default();
        notebook.add_auto(
            0,
            AUTO_AUTHOR,
            "swapped from H-14 to H-15",
            Vec::new(),
            NoteTarget::Channel(1),
            Some(9),
        );
        assert_eq!(notebook.entries()[0].mic_asset, Some(9));
    }

    fn sample_notebook() -> Notebook {
        let mut n = Notebook::default();
        n.add_manual(
            100,
            "Cole",
            "buzzing on cue 12",
            NoteTarget::Channel(4),
            vec!["rf".into()],
        );
        n.add_auto(
            200,
            AUTO_AUTHOR,
            "Mic check complete 18/18",
            Vec::new(),
            NoteTarget::Show,
            None,
        );
        n.add_manual(
            50,
            "Dana",
            "capsule sounds tired",
            NoteTarget::Channel(7),
            vec!["mic".into(), "maintenance".into()],
        );
        n
    }

    #[test]
    fn filter_by_tag() {
        let notebook = sample_notebook();
        let filtered = filter_entries(
            notebook.entries(),
            &NotebookFilter {
                tag: Some("mic"),
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].text, "capsule sounds tired");
    }

    #[test]
    fn filter_by_auto() {
        let notebook = sample_notebook();
        let auto_only = filter_entries(
            notebook.entries(),
            &NotebookFilter {
                auto: Some(true),
                ..Default::default()
            },
        );
        assert_eq!(auto_only.len(), 1);
        assert!(auto_only[0].auto);

        let manual_only = filter_entries(
            notebook.entries(),
            &NotebookFilter {
                auto: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(manual_only.len(), 2);
        assert!(manual_only.iter().all(|e| !e.auto));
    }

    #[test]
    fn filter_by_channel() {
        let notebook = sample_notebook();
        let filtered = filter_entries(
            notebook.entries(),
            &NotebookFilter {
                channel: Some(4),
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].target, NoteTarget::Channel(4));
    }

    #[test]
    fn filter_by_text_is_case_insensitive_substring() {
        let notebook = sample_notebook();
        let filtered = filter_entries(
            notebook.entries(),
            &NotebookFilter {
                text: Some("CAPSULE"),
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].text, "capsule sounds tired");
    }

    #[test]
    fn filter_combines_every_dimension_with_and_semantics() {
        let notebook = sample_notebook();
        let filtered = filter_entries(
            notebook.entries(),
            &NotebookFilter {
                auto: Some(false),
                channel: Some(4),
                ..Default::default()
            },
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].text, "buzzing on cue 12");
    }

    #[test]
    fn no_filter_returns_every_entry() {
        let notebook = sample_notebook();
        assert_eq!(
            filter_entries(notebook.entries(), &NotebookFilter::default()).len(),
            3
        );
    }

    #[test]
    fn sorted_reverse_chronological_orders_newest_first() {
        let notebook = sample_notebook();
        let sorted = sorted_reverse_chronological(notebook.entries());
        let ats: Vec<u64> = sorted.iter().map(|e| e.at).collect();
        assert_eq!(ats, vec![200, 100, 50]);
    }

    #[test]
    fn sorted_reverse_chronological_breaks_equal_timestamp_ties_by_id_descending() {
        let mut notebook = Notebook::default();
        notebook.add_auto(
            500,
            AUTO_AUTHOR,
            "first",
            Vec::new(),
            NoteTarget::Show,
            None,
        );
        notebook.add_auto(
            500,
            AUTO_AUTHOR,
            "second",
            Vec::new(),
            NoteTarget::Show,
            None,
        );
        let sorted = sorted_reverse_chronological(notebook.entries());
        assert_eq!(sorted[0].text, "second");
        assert_eq!(sorted[1].text, "first");
    }

    #[test]
    fn all_tags_is_sorted_and_deduplicated() {
        let notebook = sample_notebook();
        assert_eq!(
            all_tags(notebook.entries()),
            vec![
                "maintenance".to_string(),
                "mic".to_string(),
                "rf".to_string()
            ]
        );
    }

    #[test]
    fn all_tags_is_empty_for_an_empty_notebook() {
        assert!(all_tags(Notebook::default().entries()).is_empty());
    }

    #[test]
    fn serde_round_trips() {
        let notebook = sample_notebook();
        let json = serde_json::to_string(&notebook).expect("serialize");
        let loaded: Notebook = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(notebook, loaded);
    }
}
