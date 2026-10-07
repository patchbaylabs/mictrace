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
use crate::theme;
use patchbay_ui::md3;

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
    /// The channels this actor is on as `(channel, spare)` (spec/04 §4.1:
    /// any number, each optionally a spare), empty for a cast member not on
    /// a pack tonight. Kept in §4.1's listing order — non-spares first, then
    /// spares, each by channel id — by every mutator below.
    pub channels: Vec<(ChannelId, bool)>,
}

impl DraftActor {
    /// Restores §4.1's listing order (non-spares first, then spares, each by
    /// channel id).
    fn sort_channels(&mut self) {
        self.channels.sort_by_key(|&(id, spare)| (spare, id));
    }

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
        self.actors.push(DraftActor::default());
        let index = self.actors.len() - 1;
        if let Some(channel) = channel {
            self.add_channel(index, channel, false);
        }
        self.dirty = true;
        index
    }

    pub fn remove_actor(&mut self, index: usize) {
        if index < self.actors.len() {
            self.actors.remove(index);
            self.dirty = true;
        }
    }

    /// Puts `channel` on row `index` (as a spare or not), taking it off every
    /// other row first — a channel holds one actor (§4.1), and mirroring
    /// `mictrace_core::actor::link_actor` inside the draft keeps what the
    /// operator sees while editing equal to what Save will produce, rather
    /// than two rows both showing "Ch 1" until Save silently dropped one.
    /// The row's *other* channels are untouched. Re-adding a channel the row
    /// already has just updates its spare flag.
    pub fn add_channel(&mut self, index: usize, channel: ChannelId, spare: bool) {
        if index >= self.actors.len() {
            return;
        }
        for (i, actor) in self.actors.iter_mut().enumerate() {
            if i != index {
                actor.channels.retain(|&(c, _)| c != channel);
            }
        }
        let row = &mut self.actors[index];
        row.channels.retain(|&(c, _)| c != channel);
        row.channels.push((channel, spare));
        row.sort_channels();
        self.dirty = true;
    }

    /// Takes `channel` off row `index`.
    pub fn remove_channel(&mut self, index: usize, channel: ChannelId) {
        if let Some(row) = self.actors.get_mut(index) {
            row.channels.retain(|&(c, _)| c != channel);
            self.dirty = true;
        }
    }

    /// Flips `channel`'s spare flag on row `index`.
    pub fn set_spare(&mut self, index: usize, channel: ChannelId, spare: bool) {
        if let Some(row) = self.actors.get_mut(index) {
            if let Some(entry) = row.channels.iter_mut().find(|(c, _)| *c == channel) {
                entry.1 = spare;
                row.sort_channels();
                self.dirty = true;
            }
        }
    }

    /// The row currently holding `channel` (as primary or spare), if any —
    /// how the card context menu finds which row to scroll to for a given
    /// card.
    pub fn index_for_channel(&self, channel: ChannelId) -> Option<usize> {
        self.actors
            .iter()
            .position(|a| a.channels.iter().any(|&(c, _)| c == channel))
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
                channels: mictrace_core::actor::channels_for_actor(channels, entry.id),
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
///   `mictrace_core::actor::set_actor_channels`, so the
///   one-channel-one-actor rule lives in exactly one place.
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
        mictrace_core::actor::set_actor_channels(channels, id, &actor.channels);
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

/// The label for one of a row's channels; a channel the show no longer has
/// (resized down) reads as its bare number.
pub fn channel_label(choices: &[ChannelChoice], channel: ChannelId) -> String {
    choices
        .iter()
        .find(|c| c.id == channel)
        .map(|c| c.label.clone())
        .unwrap_or_else(|| format!("Ch {}", channel + 1))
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

                                    ui.label("");
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(crate::actor_photo::PHOTO_HINT)
                                                .small()
                                                .weak(),
                                        )
                                        .wrap(),
                                    );
                                    ui.end_row();

                                    ui.label("Channels");
                                    ui.vertical(|ui| {
                                        // Spec/05 §5.11: any number of channels, each
                                        // with a Spare checkbox and a remove button.
                                        let mut remove = None;
                                        let mut spare_change = None;
                                        for &(channel, spare) in &draft.actors[index].channels {
                                            ui.horizontal(|ui| {
                                                ui.label(channel_label(choices, channel));
                                                let mut is_spare = spare;
                                                if ui
                                                    .checkbox(&mut is_spare, "Spare")
                                                    .on_hover_text(
                                                        "Mark as this actor's backup pack — \
                                                         a label only, the channel is still \
                                                         monitored normally",
                                                    )
                                                    .changed()
                                                {
                                                    spare_change = Some((channel, is_spare));
                                                }
                                                if md3::text_button(ui, "×")
                                                    .on_hover_text(
                                                        "Take this channel off the actor",
                                                    )
                                                    .clicked()
                                                {
                                                    remove = Some(channel);
                                                }
                                            });
                                        }
                                        if let Some((channel, spare)) = spare_change {
                                            draft.set_spare(index, channel, spare);
                                        }
                                        if let Some(channel) = remove {
                                            draft.remove_channel(index, channel);
                                        }
                                        let mut add = None;
                                        md3::select(ui, "actor-channel-add", "Add channel…")
                                            .show_ui(ui, |ui| {
                                                for choice in choices.iter().filter(|c| {
                                                    !draft.actors[index]
                                                        .channels
                                                        .iter()
                                                        .any(|&(id, _)| id == c.id)
                                                }) {
                                                    if ui
                                                        .selectable_label(false, &choice.label)
                                                        .clicked()
                                                    {
                                                        add = Some(choice.id);
                                                    }
                                                }
                                            });
                                        if let Some(channel) = add {
                                            // A second channel for an actor who already
                                            // has one is almost always the backup pack.
                                            let spare = !draft.actors[index].channels.is_empty();
                                            draft.add_channel(index, channel, spare);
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

/// The `ChannelUpdated` snapshots a library save must broadcast: one per
/// channel whose client-visible identity moved between `before` and `now` —
/// its link, its spare flag, or the profile it resolves to (name, role,
/// pronouns, headshot). The caller wraps them via
/// `WirePhotos::channel_updated`, which adds each headshot's `photo_id`.
///
/// Profiles are compared across the *two* libraries. Comparing both sides
/// through the post-edit library would call every in-place edit
/// "unchanged" (same link, same entry), so edited headshots, names and roles
/// would never reach connected clients.
pub fn changed_channel_snapshots(
    before: (&[ChannelEntry], &ActorLibrary),
    now: (&[ChannelEntry], &ActorLibrary),
) -> Vec<mictrace_proto::ChannelSnapshot> {
    let ((was_channels, was_library), (now_channels, now_library)) = (before, now);
    now_channels
        .iter()
        .zip(was_channels.iter())
        .filter(|(now, was)| {
            now.actor_link != was.actor_link
                || now.spare != was.spare
                || now_library.profile_for(now.actor_link)
                    != was_library.profile_for(was.actor_link)
        })
        .map(|(entry, _)| {
            mictrace_core::wire::channel_snapshot(entry, now_library.profile_for(entry.actor_link))
        })
        .collect()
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
        assert_eq!(draft.actors[0].channels, vec![(1, false)]);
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
        draft.add_channel(index, 0, false);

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

    /// Moving an actor is now remove + add; the other channels stay put.
    #[test]
    fn swapping_an_actors_channel_unlinks_the_old_one() {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();
        chans[0].actor_link = Some(anna);

        let mut draft = build_draft(&library, &chans);
        draft.remove_channel(0, 0);
        draft.add_channel(0, 2, false);
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(chans[0].actor_link, None);
        assert_eq!(chans[2].actor_link, Some(anna));
    }

    /// spec/04 §4.1: one actor on a primary and a spare channel, saved and
    /// reloaded into a draft unchanged.
    #[test]
    fn an_actor_with_a_spare_channel_round_trips() {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();

        let mut draft = build_draft(&library, &chans);
        draft.add_channel(0, 2, true);
        draft.add_channel(0, 0, false);
        apply_draft(&draft, &resolved_photos(&draft), &mut library, &mut chans);

        assert_eq!(chans[0].actor_link, Some(anna));
        assert!(!chans[0].spare);
        assert_eq!(chans[2].actor_link, Some(anna));
        assert!(chans[2].spare);
        assert_eq!(
            build_draft(&library, &chans).actors[0].channels,
            vec![(0, false), (2, true)]
        );
    }

    #[test]
    fn set_spare_flips_the_flag_and_reorders_the_row() {
        let mut draft = ActorLibraryDraft::default();
        let index = draft.add_actor(None);
        draft.add_channel(index, 1, false);
        draft.add_channel(index, 2, true);

        draft.set_spare(index, 1, true);
        draft.set_spare(index, 2, false);

        assert_eq!(draft.actors[index].channels, vec![(2, false), (1, true)]);
    }

    /// The draft enforces the one-actor-per-channel rule *while editing*, so
    /// the window can never show two rows claiming one channel and then
    /// silently drop one at Save — and it takes only that channel, not the
    /// losing row's others.
    #[test]
    fn adding_a_channel_already_taken_clears_it_off_the_other_row() {
        let mut draft = ActorLibraryDraft::default();
        let first = draft.add_actor(None);
        let second = draft.add_actor(None);
        draft.add_channel(first, 1, false);
        draft.add_channel(first, 2, true);

        draft.add_channel(second, 1, false);

        assert_eq!(draft.actors[first].channels, vec![(2, true)]);
        assert_eq!(draft.actors[second].channels, vec![(1, false)]);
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
        draft.add_channel(index, 1, false);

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
        assigned.add_channel(0, 1, false);
        assert!(assigned.is_dirty());

        assert!(!build_draft(&library, &chans).is_dirty());
    }

    #[test]
    fn channel_choices_pair_the_index_with_the_patch_editor_name() {
        let choices = channel_choices(&channels());
        assert_eq!(choices[0].label, "Ch 1 — Lav 1");
        assert_eq!(channel_label(&choices, 2), "Ch 3 — Lav 3");
        assert_eq!(
            channel_label(&choices, 99),
            "Ch 100",
            "a channel that no longer exists reads as its number, not a crash"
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
        assert_eq!(draft.actors[index].channels, vec![(3, false)]);
        assert_eq!(draft.index_for_channel(3), Some(index));
    }

    // --- changed_channel_snapshots ------------------------------------

    fn run_save(
        mutate: impl FnOnce(&mut ActorLibrary, &mut Vec<ChannelEntry>),
    ) -> Vec<mictrace_proto::ChannelSnapshot> {
        let (mut library, anna) = library_with_anna();
        let mut chans = channels();
        chans[1].actor_link = Some(anna);
        let (was_library, was_chans) = (library.clone(), chans.clone());
        mutate(&mut library, &mut chans);
        changed_channel_snapshots((&was_chans, &was_library), (&chans, &library))
    }

    #[test]
    fn an_in_place_headshot_edit_is_broadcast_for_the_linked_channel() {
        let changed = run_save(|library, _| {
            let anna = library.actors[0].id;
            library.get_mut(anna).expect("anna").profile.photo = Some("actors/anna-2.jpg".into());
        });
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].id, 1);
        assert_eq!(
            changed[0].actor.as_ref().and_then(|a| a.photo.as_deref()),
            Some("actors/anna-2.jpg")
        );
    }

    #[test]
    fn name_link_and_spare_changes_are_each_broadcast() {
        let renamed = run_save(|library, _| {
            let anna = library.actors[0].id;
            library.get_mut(anna).expect("anna").profile.name = "Annie".into();
        });
        assert_eq!(renamed.len(), 1);

        let relinked = run_save(|library, chans| {
            let anna = library.actors[0].id;
            chans[1].actor_link = None;
            chans[2].actor_link = Some(anna);
        });
        assert_eq!(
            relinked.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![1, 2]
        );

        let spared = run_save(|_, chans| chans[1].spare = true);
        assert_eq!(spared.len(), 1);
        assert!(spared[0].spare);
    }

    #[test]
    fn an_unchanged_save_broadcasts_nothing() {
        assert!(run_save(|_, _| {}).is_empty());
    }
}
