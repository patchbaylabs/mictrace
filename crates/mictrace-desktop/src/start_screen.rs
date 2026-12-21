//! Start screen (spec/05-desktop-ui.md §5.14): the full-window takeover every
//! launch opens on, in place of silently reopening the last show. It lists
//! this machine's recent shows to open, an "Open show…" file picker, **New
//! show**, and **Connect to a server…** (straight to the setup wizard's
//! Client connection step, §5.13). New show depends on whether this machine
//! has a starting point (§5.1): with one, most of what the wizard asks is
//! already decided, so New show opens a copy of it straight onto the grid
//! and a separate **Setup wizard…** button offers the guided path; without
//! one, New show… *is* the guided path (the wizard at its Mode step).
//!
//! Same split as `setup_wizard.rs`: the flow state and the pure decisions
//! (when it activates, keyboard selection, which action gets the one filled
//! button) live here and are unit-tested without an `egui::Context`; the
//! painting, and the actions that need `MictraceApp` (opening a show,
//! starting the launch-deferred network/audio), live in `app.rs`'s
//! `render_start_screen`.

use crate::setup_wizard::RecentShowRow;

/// Whether launch opens on the start screen. It doesn't when the operator
/// already chose what this run is for:
///
/// - `--connect=<host[:port]>` launches straight into client mode;
/// - an armed last-server record (spec/03 §3.7 launch reconnect: the app
///   quit while connected as a client) reconnects on its own, and a screen
///   asking which show to open would just sit in front of that.
pub fn activates_at_launch(cli_connect: bool, launch_reconnect_armed: bool) -> bool {
    !cli_connect && !launch_reconnect_armed
}

/// The action that gets the screen's one filled button (spec/05 §5.10's "at
/// most one filled button per view"): opening the selected recent show when
/// there is one, otherwise starting a new show. Fixed for the life of one
/// start screen, since the recents list is built once when it opens, so the
/// button's widget kind never flips under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryAction {
    OpenRecent,
    NewShow,
}

pub fn primary_action(has_recents: bool) -> PrimaryAction {
    if has_recents {
        PrimaryAction::OpenRecent
    } else {
        PrimaryAction::NewShow
    }
}

/// Moves the recents selection by `delta` rows (arrow keys), clamped to the
/// list rather than wrapping: holding ↓ stops on the oldest show instead of
/// cycling back to the newest.
pub fn step_pick(pick: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    pick.saturating_add_signed(delta).min(len - 1)
}

/// The app logo (repo-root `app-icon.png`, the same image `main.rs` uses for
/// the window icon), shown at the top of the left column.
pub const LOGO_PNG: &[u8] = include_bytes!("../../../app-icon.png");

/// Turns the logo's RGBA pixels into a white mask for the dark start
/// screen, which `app.rs` then tints (`egui::Image::tint`). The icon is
/// teal line art meant for light backgrounds: its strokes would sit
/// muddy on `BG_CHROME`, and a plain tint can only darken (it multiplies).
///
/// Coverage is the pixel's alpha times how far it is from white, so both
/// transparent and white areas (the waveform cut into the mic) drop out and
/// the strokes stay solid, with anti-aliased edges kept as partial alpha.
/// `INK` is the darkest channel value treated as fully inked (the teal's
/// minimum channel sits well below it).
pub fn logo_mask(rgba: &[u8]) -> Vec<u8> {
    const INK: f32 = 160.0;
    rgba.chunks_exact(4)
        .flat_map(|px| {
            let darkest = px[0].min(px[1]).min(px[2]) as f32;
            let ink = ((255.0 - darkest) / (255.0 - INK)).clamp(0.0, 1.0);
            let alpha = (px[3] as f32 * ink).round() as u8;
            [255, 255, 255, alpha]
        })
        .collect()
}

/// What New show does (spec/05 §5.14), decided by whether this machine has a
/// starting point when the screen opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewShowAction {
    /// Straight to the grid on a copy of the starting point. The setup
    /// wizard gets its own button.
    FromStartingPoint,
    /// The setup wizard at Mode, the only button that reaches it.
    Wizard,
}

pub fn new_show_action(has_starting_point: bool) -> NewShowAction {
    if has_starting_point {
        NewShowAction::FromStartingPoint
    } else {
        NewShowAction::Wizard
    }
}

/// New show's label: an ellipsis only when it leads on to more questions
/// (the wizard), the platform convention.
pub fn new_show_label(action: NewShowAction) -> &'static str {
    match action {
        NewShowAction::FromStartingPoint => "New show",
        NewShowAction::Wizard => "New show…",
    }
}

/// What a frame of the start screen asks `app.rs` to do once rendering
/// finishes.
#[derive(Debug, Clone, PartialEq)]
pub enum StartExit {
    /// Keep showing the start screen.
    Stay,
    /// A show was opened, or a new one started from the starting point:
    /// close the screen and run what launch deferred.
    Opened,
    /// Open the setup wizard at its Mode step.
    SetupWizard,
    /// Open the setup wizard at its Client connection step.
    ConnectToServer,
}

/// The start screen's own transient state. The show it opens lands on
/// `MictraceApp`'s fields through the same path File → Open uses.
pub struct StartScreenState {
    /// Built once, when the screen opens (`setup_wizard::
    /// build_recent_show_rows`'s doc comment on why never per frame).
    pub recents: Vec<RecentShowRow>,
    /// Index into `recents`; the most recent show is preselected, so Enter
    /// right after launch reopens what was open last time.
    pub pick: usize,
    /// Fixed when the screen opens, like the recents, so the button row
    /// doesn't change under the pointer.
    pub new_show: NewShowAction,
    /// The tinted-mask logo texture, uploaded on the first frame
    /// (`app.rs`) and dropped with the screen.
    pub logo: Option<egui::TextureHandle>,
}

impl StartScreenState {
    pub fn new(recents: Vec<RecentShowRow>, has_starting_point: bool) -> Self {
        Self {
            recents,
            pick: 0,
            new_show: new_show_action(has_starting_point),
            logo: None,
        }
    }

    pub fn primary_action(&self) -> PrimaryAction {
        primary_action(!self.recents.is_empty())
    }

    pub fn picked(&self) -> Option<&RecentShowRow> {
        self.recents.get(self.pick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn row(name: &str) -> RecentShowRow {
        RecentShowRow {
            path: PathBuf::from(format!("/shows/{name}/{name}.mictrace")),
            name: name.to_string(),
            channel_count: 24,
            when: "today".to_string(),
        }
    }

    #[test]
    fn activates_on_an_ordinary_launch() {
        assert!(activates_at_launch(false, false));
    }

    #[test]
    fn a_cli_connect_skips_it() {
        assert!(!activates_at_launch(true, false));
    }

    #[test]
    fn an_armed_launch_reconnect_skips_it() {
        assert!(!activates_at_launch(false, true));
    }

    #[test]
    fn opening_a_recent_is_primary_only_when_there_are_recents() {
        assert_eq!(primary_action(true), PrimaryAction::OpenRecent);
        assert_eq!(primary_action(false), PrimaryAction::NewShow);
        assert_eq!(
            StartScreenState::new(Vec::new(), false).primary_action(),
            PrimaryAction::NewShow
        );
    }

    #[test]
    fn the_newest_show_is_preselected() {
        let state = StartScreenState::new(vec![row("hamilton"), row("rent")], false);
        assert_eq!(state.picked().map(|r| r.name.as_str()), Some("hamilton"));
    }

    #[test]
    fn a_starting_point_makes_new_show_direct() {
        assert_eq!(new_show_action(true), NewShowAction::FromStartingPoint);
        assert_eq!(new_show_action(false), NewShowAction::Wizard);
        assert_eq!(
            StartScreenState::new(Vec::new(), true).new_show,
            NewShowAction::FromStartingPoint
        );
    }

    #[test]
    fn only_the_wizard_path_gets_an_ellipsis() {
        assert_eq!(new_show_label(NewShowAction::FromStartingPoint), "New show");
        assert_eq!(new_show_label(NewShowAction::Wizard), "New show…");
    }

    #[test]
    fn logo_mask_keeps_strokes_and_drops_white_and_transparent() {
        let teal = [90, 150, 150, 255];
        let white = [255, 255, 255, 255];
        let clear = [0, 0, 0, 0];
        let edge = [90, 150, 150, 128];
        let px: Vec<u8> = [teal, white, clear, edge].concat();
        let mask = logo_mask(&px);
        let alphas: Vec<u8> = mask.chunks_exact(4).map(|p| p[3]).collect();
        assert_eq!(alphas, vec![255, 0, 0, 128]);
        assert!(mask.chunks_exact(4).all(|p| p[..3] == [255, 255, 255]));
    }

    #[test]
    fn the_bundled_logo_decodes_and_keeps_some_ink() {
        let img = image::load_from_memory(LOGO_PNG)
            .expect("bundled logo decodes")
            .into_rgba8();
        let mask = logo_mask(img.as_raw());
        assert!(mask.chunks_exact(4).any(|p| p[3] == 255));
        assert!(mask.chunks_exact(4).any(|p| p[3] == 0));
    }

    #[test]
    fn step_pick_clamps_at_both_ends() {
        assert_eq!(step_pick(0, -1, 3), 0);
        assert_eq!(step_pick(0, 1, 3), 1);
        assert_eq!(step_pick(2, 1, 3), 2);
        assert_eq!(step_pick(1, -1, 3), 0);
    }

    #[test]
    fn step_pick_on_an_empty_list_stays_at_zero() {
        assert_eq!(step_pick(0, 1, 0), 0);
        assert_eq!(step_pick(0, -1, 0), 0);
    }
}
