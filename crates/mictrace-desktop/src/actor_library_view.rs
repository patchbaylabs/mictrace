//! Actor Library window (spec/05-desktop-ui.md §5.11, spec/04 §4.1's
//! `ActorLibrary`, TODO X.31): the show's cast, each person held once, with
//! "+ Add new actor", Name/Role/Pronouns/headshot fields, a per-actor
//! channel assignment picker, and an explicit **Save**.
//!
//! Same split as `groups_panel`/`mic_asset_view` (those modules' own doc
//! comments): the pure, unit-tested draft/commit logic lives here as free
//! functions; [`show`] is thin painting on top, and `app.rs`'s deferred
//! viewport stays the glue holding the `Arc<Mutex<..>>` state.
//!
//! ## Why an explicit Save
//!
//! Everything else in the app writes straight through to live project state
//! and waits for File→Save to reach disk (`mictrace_core::project::Autosave`
//! exists per spec/01 §persistence but this desktop build hasn't wired it up
//! — see `app.rs::finalize_mic_fingerprints`' note on that gap). Casting
//! doesn't fit that shape: an operator types a name, a role and pronouns,
//! picks a headshot and chooses a channel as *one* action, and the
//! intermediate frames of that ("Ann", "Anna R") are not states anyone wants
//! broadcast to every connected client's card grid. So the window edits an
//! [`ActorLibraryDraft`] — a plain buffer — and only [`apply_draft`] touches
//! real state. That also buys **Revert** for free, and it's what makes the
//! photo rule below possible.
//!
//! ## Headshots are copied only on Save
//!
//! A picked headshot is held as an absolute source path in
//! [`DraftActor::picked_photo`] and copied into the project directory
//! (`crate::actor_photo::copy_into_project_dir`, spec/04 §4.6) only when
//! Save commits — so a Revert (or just closing the window) never leaves an
//! orphan image behind in the show folder. This is the same rule M5.11's
//! `ActorEditForm` already documented, kept intact.
//!
//! The copy itself is I/O and therefore happens in `app.rs`, which resolves
//! every draft row's photo to a project-relative path *before* calling
//! [`apply_draft`] — so the commit logic below stays pure and testable with
//! no filesystem anywhere near it.

use std::path::PathBuf;

use mictrace_core::actor::{ActorId, ActorLibrary, ActorProfile};
use mictrace_core::patch::ChannelId;
use mictrace_core::project::ChannelEntry;

use crate::card_photo::CardLabel;
use patchbay_ui::md3;
use crate::theme;

// --- Draft buffer ----------------------------------------------------------

/// One editable row in the Actor Library window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DraftActor {
    /// The library entry this row edits, or `None` for a row added by "+"
    /// that [`apply_draft`] will create on Save.
    pub id: Option<ActorId>,
    pub name: String,
    pub role: String,
    pub pronouns: String,
    /// The headshot already stored for this actor, relative to the project
    /// directory — carried through unedited unless `picked_photo` replaces
    /// it or `remove_photo` clears it.
    pub existing_photo: Option<String>,
    /// An operator-picked source file Save should copy into the project
    /// directory (this module's doc comment on why the copy waits).
    pub picked_photo: Option<PathBuf>,
    /// "Remove photo" was clicked. Mutually exclusive with `picked_photo`
    /// by construction — picking clears this and vice versa (see
    /// [`DraftActor::pick_photo`]/[`DraftActor::clear_photo`]).
    pub remove_photo: bool,
    /// Which channel this actor is assigned to (spec/05 §5.11's per-actor
    /// picker), or `None` for a cast member not on a pack tonight.
    pub channel: Option<ChannelId>,
}

impl DraftActor {
    pub fn pick_photo(&mut self, source: PathBuf) {
        self.picked_photo = Some(source);
        self.remove_photo = false;
    }

    pub fn clear_photo(&mut self) {
        self.picked_photo = None;
        self.remove_photo = true;
    }

    /// Whether this row currently shows *any* headshot — drives whether the
    /// "Remove photo" button is offered.
    pub fn has_photo(&self) -> bool {
        self.picked_photo.is_some() || (self.existing_photo.is_some() && !self.remove_photo)
    }

    /// What the headshot field should read: the picked file's name, the
    /// stored relative path, or "(none)".
    pub fn photo_label(&self) -> String {
        if let Some(picked) = &self.picked_photo {
            return picked
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| picked.display().to_string());
        }
        if self.remove_photo {
            return "(none)".to_string();
        }
        self.existing_photo
            .clone()
            .unwrap_or_else(|| "(none)".to_string())
    }

    /// True when the operator has left every field blank — an accidental
    /// "+" click with nothing typed. [`apply_draft`] drops these rather
    /// than seeding the cast with nameless placeholders.
    pub fn is_blank(&self) -> bool {
        self.name.trim().is_empty()
            && self.role.trim().is_empty()
            && self.pronouns.trim().is_empty()
            && !self.has_photo()
    }

    /// The profile this row commits to, given its photo already resolved to
    /// a project-relative path (see [`apply_draft`]'s `photos` parameter).
    /// `notes` is carried by the caller from the existing entry — it's a
    /// backlink maintained by the Notebook, never operator-entered here
    /// (`ActorProfile::notes`' own doc comment).
    fn to_profile(&self, photo: Option<String>, notes: Vec<u64>) -> ActorProfile {
        ActorProfile {
            name: self.name.trim().to_string(),
            role: self.role.trim().to_string(),
            photo,
            pronouns: {
                let trimmed = self.pronouns.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            },
            notes,
        }
    }
}

/// The whole window's edit buffer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActorLibraryDraft {
    pub actors: Vec<DraftActor>,
    /// Set by every mutation the window makes — drives the Save button's
    /// enabled state and the unsaved marker. Never cleared in place: a
    /// committed Save is followed by rebuilding the whole draft from the
    /// now-updated live state ([`build_draft`], which starts clean), so
    /// "saved" and "freshly opened" are the same state by construction
    /// rather than two paths that could drift.
    dirty: bool,
}

impl ActorLibraryDraft {
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Appends an empty row for spec/05 §5.11's "+ Add new actor", returning
    /// its index so the caller can focus it. `channel` pre-assigns the row —
    /// how the card context menu's "Edit actor…" opens the window ready to
    /// cast the channel that was right-clicked.
    pub fn add_actor(&mut self, channel: Option<ChannelId>) -> usize {
        self.actors.push(DraftActor {
            channel,
            ..Default::default()
        });
        self.dirty = true;
        self.actors.len() - 1
    }

    pub fn remove_actor(&mut self, index: usize) {
        if index < self.actors.len() {
            self.actors.remove(index);
            self.dirty = true;
        }
    }

    /// Assigns `index`'s row to `channel`, clearing that channel off any
    /// other row first. Mirrors `mictrace_core::actor::assign_actor`'s
    /// exclusivity rules inside the draft, so what the operator sees while
    /// editing matches what Save will actually produce — otherwise two rows
    /// could both show "Ch 1" until Save silently dropped one.
    pub fn assign_channel(&mut self, index: usize, channel: Option<ChannelId>) {
        if index >= self.actors.len() {
            return;
        }
        if let Some(target) = channel {
            for (i, actor) in self.actors.iter_mut().enumerate() {
                if i != index && actor.channel == Some(target) {
                    actor.channel = None;
                }
            }
        }
        self.actors[index].channel = channel;
        self.dirty = true;
    }

    /// The row currently assigned to `channel`, if any — how the card
    /// context menu finds which row to scroll to for a given card.
    pub fn index_for_channel(&self, channel: ChannelId) -> Option<usize> {
        self.actors.iter().position(|a| a.channel == Some(channel))
    }
}

/// Snapshots live library + channel state into a fresh editable draft
/// (spec/05 §5.11's window open, and Revert). Rows come out in library
/// order, each carrying whichever channel it's currently assigned to.
pub fn build_draft(library: &ActorLibrary, channels: &[ChannelEntry]) -> ActorLibraryDraft {
    ActorLibraryDraft {
        actors: library
            .actors
            .iter()
            .map(|entry| DraftActor {
                id: Some(entry.id),
                name: entry.profile.name.clone(),
                role: entry.profile.role.clone(),
                pronouns: entry.profile.pronouns.clone().unwrap_or_default(),
                existing_photo: entry.profile.photo.clone(),
                picked_photo: None,
                remove_photo: false,
                channel: mictrace_core::actor::channel_for_actor(channels, entry.id),
            })
            .collect(),
        dirty: false,
    }
}

/// The Save commit: writes `draft` back into `library` and `channels`.
///
/// `photos` is one already-resolved project-relative headshot path per draft
/// row, positionally aligned with `draft.actors` — `app.rs` produces it by
/// copying each `picked_photo` into the project directory before calling
/// this, keeping the filesystem out of this function (module doc comment).
///
/// Rules, in order:
/// - blank rows ([`DraftActor::is_blank`]) are dropped, never saved;
/// - a row with an `id` overwrites that library entry's profile in place, so
///   the edit follows the person to every channel they're on;
/// - a row without one is added, taking a fresh id;
/// - library entries no longer present in the draft are **removed**, and
///   every channel that linked to them unlinked (that's the window's Delete
///   button landing);
/// - channel assignment is applied through
///   `mictrace_core::actor::assign_actor`, so the one-actor-one-channel /
///   one-channel-one-actor rules live in exactly one place.
pub fn apply_draft(
    draft: &ActorLibraryDraft,
    photos: &[Option<String>],
    library: &mut ActorLibrary,
    channels: &mut [ChannelEntry],
) {
    let kept: Vec<(usize, &DraftActor)> = draft
        .actors
        .iter()
        .enumerate()
        .filter(|(_, actor)| !actor.is_blank())
        .collect();

    // Removals first: an entry the operator deleted from the window is gone
    // from the library *and* unlinked everywhere, so no channel is left
    // holding a dangling id (`Project::remove_actor`'s pairing, applied here
    // over the two halves this function already holds).
    let surviving: Vec<ActorId> = kept.iter().filter_map(|(_, a)| a.id).collect();
    let removed: Vec<ActorId> = library
        .actors
        .iter()
        .map(|e| e.id)
        .filter(|id| !surviving.contains(id))
        .collect();
    for id in removed {
        library.remove(id);
        mictrace_core::actor::unlink_actor(channels, id);
    }

    for (index, actor) in kept {
        let photo = photos.get(index).cloned().flatten();
        let id = match actor.id.filter(|id| library.get(*id).is_some()) {
            Some(id) => {
                let existing = library.get_mut(id).expect("just checked it resolves");
                existing.profile = actor.to_profile(photo, existing.profile.notes.clone());
                id
            }
            // Either a brand-new row, or one whose entry vanished from the
            // library between build_draft and Save (nothing does that today
            // — the window is the only writer — but re-adding is the
            // non-destructive reading of "the operator still wants this
            // person in the cast").
            None => library.add(actor.to_profile(photo, Vec::new())),
        };
        mictrace_core::actor::assign_actor(channels, id, actor.channel);
    }
}

/// Which draft rows still hold an un-copied picked headshot, as
/// `(index, source path)` — `app.rs` walks this to do the copies right
/// before [`apply_draft`], rather than re-deriving the same filter there.
pub fn pending_photo_copies(draft: &ActorLibraryDraft) -> Vec<(usize, PathBuf)> {
    draft
        .actors
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.is_blank())
        .filter_map(|(i, a)| a.picked_photo.clone().map(|p| (i, p)))
        .collect()
}

/// The project-relative photo path each draft row should commit to when no
/// copy is needed — the `photos` argument [`apply_draft`] wants, before
/// `app.rs` overwrites the entries that had a freshly picked file. Split out
/// so the "carry the existing photo / honour Remove" decision is testable on
/// its own.
pub fn resolved_photos(draft: &ActorLibraryDraft) -> Vec<Option<String>> {
    draft
        .actors
        .iter()
        .map(|a| {
            if a.remove_photo {
                None
            } else {
                a.existing_photo.clone()
            }
        })
        .collect()
}

// --- Painting --------------------------------------------------------------

/// What one frame of the window wants `app.rs` to do. Painting can't hold
/// `&mut MictraceApp` (every deferred viewport in this codebase works around
/// the same constraint), so [`show`] returns these instead.
#[derive(Debug, Clone, PartialEq)]
pub enum ActorAction {
    /// "Choose photo…" on the row at this index — `app.rs` opens the
    /// `rfd::FileDialog` (I/O, not this module's job) and stores the result
    /// via [`DraftActor::pick_photo`].
    PickPhoto(usize),
    /// Commit the draft (spec/05 §5.11's Save button).
    Save,
    /// Discard the draft and rebuild it from live state.
    Revert,
}

/// One channel the assignment picker can offer, resolved for painting.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelChoice {
    pub id: ChannelId,
    /// `"Ch 1 — Lav 12"`: the channel's index and its patch-editor name,
    /// which together are how an operator recognizes a pack.
    pub label: String,
}

/// The assignment picker's options, in channel order.
pub fn channel_choices(channels: &[ChannelEntry]) -> Vec<ChannelChoice> {
    channels
        .iter()
        .map(|c| ChannelChoice {
            id: c.id,
            label: if c.name.trim().is_empty() {
                format!("Ch {}", c.id + 1)
            } else {
                format!("Ch {} — {}", c.id + 1, c.name)
            },
        })
        .collect()
}

/// The label for whatever channel a row is assigned to, or "Unassigned".
pub fn channel_label(choices: &[ChannelChoice], channel: Option<ChannelId>) -> String {
    channel
        .and_then(|id| choices.iter().find(|c| c.id == id))
        .map(|c| c.label.clone())
        .unwrap_or_else(|| "Unassigned".to_string())
}

/// Paints the window body. `photo_thumb` is called to draw one row's
/// headshot preview — `app.rs` supplies it, since resolving a relative path
/// into a texture needs the project directory and the
/// `card_photo::PhotoTextureCache` it owns.
///
/// `card_label` is spec/05 §5.11's grid-wide "Cards show" toggle. Unlike
/// everything else in this window it is **not** part of the draft and needs
/// no Save: it's a display preference, not cast data, so it applies to the
/// grid the moment it's clicked — the same immediate feedback
/// Settings→Appearance's photo-opacity slider gives.
pub fn show(
    ui: &mut egui::Ui,
    draft: &mut ActorLibraryDraft,
    choices: &[ChannelChoice],
    card_label: &mut CardLabel,
    mut photo_thumb: impl FnMut(&mut egui::Ui, &DraftActor),
) -> Vec<ActorAction> {
    let mut actions = Vec::new();

    ui.horizontal(|ui| {
        // spec/05 §5.11's "+ Add new actor": the button is the "+", the
        // label sits beside it so the affordance is legible rather than a
        // bare glyph an operator has to hover to understand. Outlined --
        // this row's recommended action is Save, on the far side (X.39).
        if md3::outlined_button(ui, "  +  ")
            .on_hover_text("Add a new actor to the cast")
            .clicked()
        {
            draft.add_actor(None);
        }
        ui.label("Add new actor");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // The one recommended action in this window -- Filled; Revert
            // is the lowest emphasis available (X.39).
            let (mut save_clicked, mut revert_clicked) = (false, false);
            ui.add_enabled_ui(draft.is_dirty(), |ui| {
                revert_clicked = md3::text_button(ui, "Revert").clicked();
                save_clicked = md3::filled_button(ui, "Save").clicked();
            });
            if save_clicked {
                actions.push(ActorAction::Save);
            }
            if revert_clicked {
                actions.push(ActorAction::Revert);
            }
            if draft.is_dirty() {
                ui.label(egui::RichText::new("● unsaved").color(theme::WARN));
            }
        });
    });
    ui.horizontal(|ui| {
        ui.label("Cards show:");
        // A mutually-exclusive pair -- md3::tabs (X.39).
        let options = [CardLabel::ActorName, CardLabel::ActorRole];
        let selected = options.iter().position(|&o| o == *card_label).unwrap_or(0);
        let labels: Vec<&str> = options.iter().map(|o| o.label()).collect();
        if let Some(i) = md3::tabs(ui, selected, &labels) {
            *card_label = options[i];
        }
        ui.label(
            egui::RichText::new("(applies immediately — no Save needed)")
                .color(theme::TEXT_FAINT)
                .small(),
        );
    });
    ui.separator();

    if draft.actors.is_empty() {
        ui.add_space(12.0);
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new("No actors yet — press + to add the first one.")
                    .color(theme::TEXT_DIM),
            );
        });
        return actions;
    }

    let mut remove_index = None;
    egui::ScrollArea::vertical().show(ui, |ui| {
        for index in 0..draft.actors.len() {
            ui.push_id(index, |ui| {
                // One raised card per cast member, in place of a bare
                // `horizontal_top` + trailing `ui.separator()` -- md3::card
                // reads better as "one person's record" than a hairline
                // between otherwise-undifferentiated rows (X.39).
                md3::card(ui).show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        photo_thumb(ui, &draft.actors[index]);
                        ui.vertical(|ui| {
                            egui::Grid::new("actor-fields")
                                .num_columns(2)
                                .spacing([8.0, 4.0])
                                .show(ui, |ui| {
                                    ui.label("Name");
                                    if ui
                                        .add(md3::text_field(&mut draft.actors[index].name))
                                        .changed()
                                    {
                                        draft.mark_dirty();
                                    }
                                    ui.end_row();

                                    ui.label("Role");
                                    if ui
                                        .add(md3::text_field(&mut draft.actors[index].role))
                                        .changed()
                                    {
                                        draft.mark_dirty();
                                    }
                                    ui.end_row();

                                    ui.label("Pronouns");
                                    if ui
                                        .add(md3::text_field(&mut draft.actors[index].pronouns))
                                        .changed()
                                    {
                                        draft.mark_dirty();
                                    }
                                    ui.end_row();

                                    ui.label("Headshot");
                                    ui.horizontal(|ui| {
                                        ui.label(draft.actors[index].photo_label());
                                        if md3::outlined_button(ui, "Choose photo…").clicked() {
                                            actions.push(ActorAction::PickPhoto(index));
                                        }
                                        if draft.actors[index].has_photo()
                                            && md3::text_button(ui, "Remove photo").clicked()
                                        {
                                            draft.actors[index].clear_photo();
                                            draft.mark_dirty();
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("Channel");
                                    ui.horizontal(|ui| {
                                        let current =
                                            channel_label(choices, draft.actors[index].channel);
                                        let mut assign_to = None;
                                        md3::select(ui, "actor-channel", current).show_ui(
                                            ui,
                                            |ui| {
                                                if ui
                                                    .selectable_label(
                                                        draft.actors[index].channel.is_none(),
                                                        "Unassigned",
                                                    )
                                                    .clicked()
                                                {
                                                    assign_to = Some(None);
                                                }
                                                for choice in choices {
                                                    if ui
                                                        .selectable_label(
                                                            draft.actors[index].channel
                                                                == Some(choice.id),
                                                            &choice.label,
                                                        )
                                                        .clicked()
                                                    {
                                                        assign_to = Some(Some(choice.id));
                                                    }
                                                }
                                            },
                                        );
                                        if let Some(target) = assign_to {
                                            draft.assign_channel(index, target);
                                        }
                                    });
                                    ui.end_row();
                                });
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                            // Destructive -- danger, not a plain button (X.39),
                            // same role as network_settings.rs's Revoke.
                            if md3::danger_button(ui, "Delete")
                                .on_hover_text("Remove this actor from the cast")
                                .clicked()
                            {
                                remove_index = Some(index);
                            }
                        });
                    });
                });
                ui.add_space(8.0);
            });
        }
    });
    if let Some(index) = remove_index {
        draft.remove_actor(index);
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channels() -> Vec<ChannelEntry> {
        (0u16..3)
            .map(|id| ChannelEntry {
                id,
                name: format!("Lav {}", id + 1),
                ..Default::default()
            })
            .collect()
    }

    fn library_with_anna() -> (ActorLibrary, ActorId) {
        let mut library = ActorLibrary::default();
        let id = library.add(ActorProfile {
            name: "Anna".into(),
            role: "Lead".into(),
            photo: Some("actors/anna.jpg".into()),
            pronouns: Some("she/her".into()),
            notes: vec![7],
        });
        (library, id)
    }

    #[test]
    fn build_draft_snapshots_every_actor_with_its_current_channel() {
        let (library, anna) = library_with_anna();
        let mut chans = channels();
        chans[1].actor_link = Some(anna);

        let draft = build_draft(&library, &chans);

        assert_eq!(draft.actors.len(), 1);
        assert_eq!(draft.actors[0].id, Some(anna));
        assert_eq!(draft.actors[0].name, "Anna");
        assert_eq!(draft.actors[0].pronouns, "she/her");
        assert_eq!(
            draft.actors[0].existing_photo.as_deref(),
            Some("actors/anna.jpg")
        );
        assert_eq!(draft.actors[0].channel, Some(1));
        assert!(!draft.is_dirty(), "a freshly built draft has no edits yet");
    }

    /// A round trip through the draft with no edits must leave the library
    /// and every link byte-identical — the baseline that makes any later
    /// assertion about a *specific* change meaningful.
    #[test]
    fn build_then_apply_with_no_edits_changes_nothing() {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();
        chans[1].actor_link = Some(anna);
        let before = (library.clone(), chans.clone());

        let draft = build_draft(&library, &chans);
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!((library, chans), before);
    }

    #[test]
    fn apply_draft_adds_a_new_actor_and_assigns_its_channel() {
        let mut library = ActorLibrary::default();
        let mut chans = channels();
        let mut draft = build_draft(&library, &chans);

        let index = draft.add_actor(None);
        draft.actors[index].name = "  Cole Drolet  ".into();
        draft.actors[index].role = "Stage Manager".into();
        draft.actors[index].pronouns = " he/him ".into();
        draft.assign_channel(index, Some(0));

        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(library.actors.len(), 1);
        // Whitespace an operator leaves around a pasted name is trimmed —
        // otherwise " Cole" and "Cole" would read as two different people to
        // `find_by_name`'s de-dup.
        assert_eq!(library.actors[0].profile.name, "Cole Drolet");
        assert_eq!(
            library.actors[0].profile.pronouns.as_deref(),
            Some("he/him")
        );
        assert_eq!(chans[0].actor_link, Some(0));
    }

    /// Editing an existing row overwrites that entry in place — every
    /// channel linked to the actor picks the change up, which is the whole
    /// reason the library exists.
    #[test]
    fn apply_draft_edits_an_existing_actor_in_place() {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();
        chans[0].actor_link = Some(anna);
        chans[2].actor_link = Some(anna);

        let mut draft = build_draft(&library, &chans);
        draft.actors[0].name = "Anna Reyes".into();
        draft.mark_dirty();
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(library.actors.len(), 1);
        assert_eq!(library.actors[0].id, anna);
        assert_eq!(library.actors[0].profile.name, "Anna Reyes");
    }

    /// `notes` is a Notebook-maintained backlink, not an editable field —
    /// committing an edit must carry it through rather than blanking it.
    #[test]
    fn apply_draft_preserves_an_existing_actors_notebook_backlinks() {
        let (mut library, _) = library_with_anna();
        let mut chans = channels();

        let mut draft = build_draft(&library, &chans);
        draft.actors[0].role = "Ensemble".into();
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(library.actors[0].profile.notes, vec![7]);
    }

    /// spec/05 §5.11's single-value channel picker: reassigning moves the
    /// actor, leaving the channel they came off unbound.
    #[test]
    fn reassigning_an_actor_moves_them_off_the_previous_channel() {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();
        chans[0].actor_link = Some(anna);

        let mut draft = build_draft(&library, &chans);
        draft.assign_channel(0, Some(2));
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(chans[0].actor_link, None);
        assert_eq!(chans[2].actor_link, Some(anna));
    }

    /// The draft enforces the same exclusivity *while editing*, so the
    /// window can never show two rows claiming one channel and then
    /// silently drop one at Save.
    #[test]
    fn assigning_a_channel_already_taken_clears_it_off_the_other_row() {
        let mut draft = ActorLibraryDraft::default();
        let first = draft.add_actor(None);
        let second = draft.add_actor(None);
        draft.assign_channel(first, Some(1));

        draft.assign_channel(second, Some(1));

        assert_eq!(draft.actors[first].channel, None);
        assert_eq!(draft.actors[second].channel, Some(1));
    }

    #[test]
    fn deleting_a_row_removes_the_actor_and_unlinks_their_channel() {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();
        chans[1].actor_link = Some(anna);

        let mut draft = build_draft(&library, &chans);
        draft.remove_actor(0);
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert!(library.actors.is_empty());
        assert_eq!(chans[1].actor_link, None);
    }

    /// An accidental "+" with nothing typed must not seed a nameless row —
    /// and must not consume an id either.
    #[test]
    fn a_blank_row_is_dropped_rather_than_saved() {
        let mut library = ActorLibrary::default();
        let mut chans = channels();
        let mut draft = build_draft(&library, &chans);
        draft.add_actor(None);

        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert!(library.actors.is_empty());
        assert_eq!(library.next_id(), 0);
    }

    /// A blank row that *is* assigned to a channel still counts as blank —
    /// the picker alone isn't identity — and must not leave that channel
    /// linked to nothing.
    #[test]
    fn a_blank_row_with_only_a_channel_picked_saves_nothing() {
        let mut library = ActorLibrary::default();
        let mut chans = channels();
        let mut draft = build_draft(&library, &chans);
        let index = draft.add_actor(None);
        draft.assign_channel(index, Some(1));

        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert!(library.actors.is_empty());
        assert_eq!(chans[1].actor_link, None);
    }

    #[test]
    fn remove_photo_clears_the_stored_path_on_save() {
        let (mut library, _) = library_with_anna();
        let mut chans = channels();

        let mut draft = build_draft(&library, &chans);
        draft.actors[0].clear_photo();
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(library.actors[0].profile.photo, None);
    }

    /// A picked-but-not-yet-copied headshot is reported for copying and does
    /// not overwrite the stored path until `app.rs` supplies the copied
    /// result — this is what keeps a Revert from orphaning a file.
    #[test]
    fn a_picked_photo_is_reported_for_copying_and_committed_from_the_copy() {
        let (mut library, _) = library_with_anna();
        let mut chans = channels();

        let mut draft = build_draft(&library, &chans);
        draft.actors[0].pick_photo(PathBuf::from("/tmp/new-headshot.png"));

        let pending = pending_photo_copies(&draft);
        assert_eq!(pending, vec![(0, PathBuf::from("/tmp/new-headshot.png"))]);
        // Untouched until the copy lands.
        assert_eq!(
            resolved_photos(&draft),
            vec![Some("actors/anna.jpg".to_string())]
        );

        let mut photos = resolved_photos(&draft);
        photos[0] = Some("actors/new-headshot.png".into());
        apply_draft(&draft, &photos, &mut library, &mut chans);

        assert_eq!(
            library.actors[0].profile.photo.as_deref(),
            Some("actors/new-headshot.png")
        );
    }

    /// Photo paths are positional, so a dropped blank row must not shift
    /// them — row 2's headshot has to stay row 2's.
    #[test]
    fn photos_stay_aligned_when_a_blank_row_sits_between_real_ones() {
        let mut library = ActorLibrary::default();
        let mut chans = channels();
        let mut draft = ActorLibraryDraft::default();
        draft.add_actor(None);
        draft.actors[0].name = "Anna".into();
        draft.add_actor(None); // blank, will be dropped
        draft.add_actor(None);
        draft.actors[2].name = "Bo".into();

        let photos = vec![
            Some("actors/anna.jpg".to_string()),
            None,
            Some("actors/bo.jpg".to_string()),
        ];
        apply_draft(&draft, &photos, &mut library, &mut chans);

        assert_eq!(library.actors.len(), 2);
        assert_eq!(library.actors[0].profile.name, "Anna");
        assert_eq!(
            library.actors[0].profile.photo.as_deref(),
            Some("actors/anna.jpg")
        );
        assert_eq!(library.actors[1].profile.name, "Bo");
        assert_eq!(
            library.actors[1].profile.photo.as_deref(),
            Some("actors/bo.jpg")
        );
    }

    #[test]
    fn picking_a_photo_and_removing_it_are_mutually_exclusive() {
        let mut actor = DraftActor {
            existing_photo: Some("actors/anna.jpg".into()),
            ..Default::default()
        };

        actor.clear_photo();
        assert!(actor.remove_photo);
        assert!(!actor.has_photo());

        actor.pick_photo(PathBuf::from("/tmp/new.png"));
        assert!(!actor.remove_photo, "picking must cancel a pending removal");
        assert!(actor.has_photo());
        assert_eq!(actor.photo_label(), "new.png");
    }

    /// Dirty tracking drives the Save/Revert buttons, so it has to follow
    /// every kind of edit — and a rebuild (what a committed Save does) has
    /// to come back clean.
    #[test]
    fn dirty_tracking_follows_edits_and_a_rebuild_starts_clean() {
        let (library, _) = library_with_anna();
        let chans = channels();
        let mut draft = build_draft(&library, &chans);
        assert!(!draft.is_dirty());

        draft.add_actor(None);
        assert!(draft.is_dirty());

        draft.remove_actor(0);
        assert!(draft.is_dirty());

        let mut assigned = build_draft(&library, &chans);
        assigned.assign_channel(0, Some(1));
        assert!(assigned.is_dirty());

        assert!(!build_draft(&library, &chans).is_dirty());
    }

    #[test]
    fn channel_choices_pair_the_index_with_the_patch_editor_name() {
        let choices = channel_choices(&channels());
        assert_eq!(choices[0].label, "Ch 1 — Lav 1");
        assert_eq!(channel_label(&choices, Some(2)), "Ch 3 — Lav 3");
        assert_eq!(channel_label(&choices, None), "Unassigned");
        assert_eq!(
            channel_label(&choices, Some(99)),
            "Unassigned",
            "a channel that no longer exists reads as unassigned, not a crash"
        );
    }

    #[test]
    fn a_channel_with_no_name_still_gets_a_usable_label() {
        let chans = vec![ChannelEntry {
            id: 4,
            name: "  ".into(),
            ..Default::default()
        }];
        assert_eq!(channel_choices(&chans)[0].label, "Ch 5");
    }

    #[test]
    fn add_actor_can_pre_assign_the_channel_that_opened_the_window() {
        let mut draft = ActorLibraryDraft::default();
        let index = draft.add_actor(Some(3));
        assert_eq!(draft.actors[index].channel, Some(3));
        assert_eq!(draft.index_for_channel(3), Some(index));
    }
}
