//! mictrace's menu bar, described once as data for `egui_appmenu`: the
//! standard app menu (About/Settings…/Quit — macOS renders it with the
//! running app's own name automatically, being the first submenu), plus
//! File (New/Open/Save/Save As/starting point), Show (Patch Editor/Actors/Groups/Notebook
//! — the show's own content) and Window (Connect/Diagnostics/Setup wizard…
//! — session/system surfaces) — the same split every native Mac app uses,
//! rather than stuffing Quit into File or everything-that-opens-a-window
//! into one undifferentiated menu.
//!
//! `egui_appmenu` renders this natively via `muda` on macOS and Windows, and
//! as an in-window `egui::MenuBar` everywhere else (and under `cfg(test)`,
//! where `muda` can't run — see `egui_appmenu`'s crate docs) — one
//! definition instead of the `native_menu.rs`/in-window-menu-bar pair this
//! module replaces.

use egui_appmenu::{Accelerator, EntryDef, ItemDef, Key, MenuBarDef, Predefined, SubmenuDef};

/// Which menu item was clicked, resolved by `egui_appmenu` from either a
/// native `muda` click or an in-window button — `app.rs` matches on this
/// without depending on `egui_appmenu`'s definition types anywhere else.
///
/// No `Quit` variant: [`Predefined::Quit`] handles it — macOS/Windows call
/// the OS's native quit behavior directly, and the in-window fallback
/// backend closes the viewport itself — so it never surfaces as an action
/// here, the same way the `muda`-only code this module replaces never saw a
/// `MenuEvent` for it either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuAction {
    New,
    Open,
    Save,
    SaveAs,
    /// File → Save as starting point (spec/05 §5.1, TODO X.76). Server-mode
    /// only: it captures the live show's rig.
    SaveStartingPoint,
    /// File → Clear starting point. Server-mode only, and enabled only
    /// while this machine has one (`MictraceApp::sync_menu_state`).
    ClearStartingPoint,
    About,
    /// mictrace → Settings… (⌘,) — the macOS-conventional second entry
    /// point to the window the toolbar's ⚙ cog opens. *Opens*, never
    /// toggles, unlike every item below; see [`definition`]'s comment on it.
    Settings,
    /// Show → Patch Editor (spec/05 §5.1) — the same window the toolbar's
    /// "Patch" button used to open. Server-mode only (a client holds no
    /// copy of the patch); `MictraceApp::sync_menu_state` disables the item
    /// rather than this arm silently ignoring the click.
    PatchEditor,
    /// Show → Actors (spec/05 §5.11, TODO X.31/X.46). Server-mode only,
    /// same reasoning as `PatchEditor`.
    ActorLibrary,
    /// Show → Groups (spec/05 §5.1). Server-mode only, same reasoning as
    /// `PatchEditor`.
    Groups,
    /// Show → Notebook (spec/05 §5.7). Works in both modes, unlike the
    /// three above — sits below a separator in the Show menu rather than
    /// being grouped with them.
    Notebook,
    /// Window → Connect (spec/03 §3.1, TODO M4.4).
    Connect,
    /// Window → Diagnostics (spec/05 §5.9).
    Diagnostics,
    /// Window → Setup wizard… (spec/05 §5.13, TODO X.48) — reopens the
    /// first-run setup wizard at Welcome. Not checkable like the six items
    /// above: the wizard is a full-window takeover with its own internal
    /// flow state, not a window that's simply open-or-closed, so "is it
    /// checked" has no clean meaning — picking it always (re)starts the
    /// flow at Welcome.
    SetupWizard,
}

pub type AppMenu = egui_appmenu::AppMenu<MenuAction>;

/// Items greyed out (disabled, not hidden — spec/05 §5.1) in client mode
/// because they do nothing useful there:
/// - File → New/Open/Save/Save As: the show file belongs to the server. A
///   client's state is a mirror of the server's — opening or clearing a
///   show would clobber it locally — and saving it would write the client's
///   own per-location alert settings into a show file (spec/04 §4.3).
/// - Show → Patch Editor/Actors/Groups: project state a client holds no
///   copy of.
///
/// Everything else stays live in both modes: About, Settings… (whose
/// sections hide their own server-only parts), Quit, Notebook, and the
/// whole Window menu — Connect in particular, which is how a client
/// disconnects.
pub const CLIENT_DISABLED_MENU_ACTIONS: &[MenuAction] = &[
    MenuAction::New,
    MenuAction::Open,
    MenuAction::Save,
    MenuAction::SaveAs,
    MenuAction::SaveStartingPoint,
    MenuAction::ClearStartingPoint,
    MenuAction::PatchEditor,
    MenuAction::ActorLibrary,
    MenuAction::Groups,
];

/// The menu bar definition — built once, in [`crate::app::MictraceApp::new`].
pub fn definition() -> MenuBarDef<MenuAction> {
    use MenuAction::*;

    MenuBarDef::new([
        // The app menu: macOS renders its title as the running app's own
        // name regardless of the label given here, but only because it's
        // the *first* submenu (matches `muda`'s own winit example, and
        // `egui_appmenu`'s "first submenu becomes the app menu" doc
        // comment). "About mictrace" sits at the top, the conventional
        // macOS home for it — a plain item we handle ourselves (opens our
        // own window with the trademark disclaimer) rather than
        // `Predefined::About`, which would open the system's standard about
        // panel instead.
        SubmenuDef::new(
            "mictrace",
            [
                ItemDef::new("About mictrace", About).into(),
                EntryDef::Separator,
                // "Settings… ⌘," between About and Quit, each behind its
                // own separator — Apple's own layout. ⌘, is reflexive
                // enough on macOS that leaving it unbound reads as a
                // missing feature even though the toolbar's ⚙ cog is right
                // there; the cog stays the primary entry point on every
                // platform, this is the macOS-conventional second one.
                //
                // *Opens*, never toggles, unlike every `checkable()` item
                // below: an item labelled with the ellipsis convention
                // ("this opens something") that silently closed the window
                // when picked a second time would be a small trap, and
                // Apple's own Settings items don't toggle either. Closing
                // stays with the cog and the window's own close button.
                ItemDef::new("Settings…", Settings)
                    .accelerator(Accelerator::primary(Key::Comma))
                    .into(),
                EntryDef::Separator,
                EntryDef::Predefined(Predefined::Quit),
            ],
        ),
        SubmenuDef::new(
            "File",
            [
                ItemDef::new("New", New)
                    .accelerator(Accelerator::primary(Key::N))
                    .into(),
                ItemDef::new("Open…", Open)
                    .accelerator(Accelerator::primary(Key::O))
                    .into(),
                EntryDef::Separator,
                ItemDef::new("Save", Save)
                    .accelerator(Accelerator::primary(Key::S))
                    .into(),
                ItemDef::new("Save As…", SaveAs)
                    .accelerator(Accelerator::primary_shift(Key::S))
                    .into(),
                EntryDef::Separator,
                ItemDef::new("Save as starting point", SaveStartingPoint).into(),
                ItemDef::new("Clear starting point", ClearStartingPoint).into(),
            ],
        ),
        // Show = the show's own content (spec/05 §5.1) — Patch Editor,
        // Actors and Groups are all project state a client holds no copy
        // of, so `MictraceApp::sync_menu_state` disables them in client
        // mode, the same "Server-mode only." convention the toolbar
        // buttons this replaced used. Notebook is show content too but
        // works in both modes, so it sits below a separator instead of
        // being grouped with the other three. `checkable()` on all four so
        // their checked state reads the same as the panel/window they
        // toggle — synced from `MictraceApp`'s `show_*` booleans every
        // frame, the same as the old native menu's check marks were.
        //
        // ⌘⇧A for Actors is preserved from when this lived in the Window
        // menu (TODO X.31) — ⌘A is the system Select All and must not be
        // stolen.
        SubmenuDef::new(
            "Show",
            [
                ItemDef::new("Patch Editor…", PatchEditor)
                    .checkable(false)
                    .accelerator(Accelerator::primary_shift(Key::P))
                    .into(),
                ItemDef::new("Actors…", ActorLibrary)
                    .checkable(false)
                    .accelerator(Accelerator::primary_shift(Key::A))
                    .into(),
                ItemDef::new("Groups", Groups)
                    .checkable(false)
                    .accelerator(Accelerator::primary_shift(Key::G))
                    .into(),
                EntryDef::Separator,
                ItemDef::new("Notebook", Notebook)
                    .checkable(false)
                    .accelerator(Accelerator::primary_shift(Key::N))
                    .into(),
            ],
        ),
        // Window = session/system surfaces, never mode-gated — the
        // conventional home for "show me this window" (spec/05 §5.1).
        SubmenuDef::new(
            "Window",
            [
                ItemDef::new("Connect…", Connect)
                    .checkable(false)
                    .accelerator(Accelerator::primary_shift(Key::C))
                    .into(),
                ItemDef::new("Diagnostics", Diagnostics)
                    .checkable(false)
                    .accelerator(Accelerator::primary_shift(Key::D))
                    .into(),
                EntryDef::Separator,
                // A plain item, not checkable like Connect/Diagnostics
                // above — see `MenuAction::SetupWizard`'s doc comment for
                // why "checked" has no clean meaning here.
                ItemDef::new("Setup wizard…", SetupWizard).into(),
            ],
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client must always be able to reach the Connect window (it's how
    /// it disconnects) and the rest of the session/system surfaces.
    #[test]
    fn client_keeps_connect_settings_and_session_items() {
        for action in [
            MenuAction::Connect,
            MenuAction::Diagnostics,
            MenuAction::SetupWizard,
            MenuAction::Settings,
            MenuAction::About,
            MenuAction::Notebook,
        ] {
            assert!(
                !CLIENT_DISABLED_MENU_ACTIONS.contains(&action),
                "{action:?} must stay enabled in client mode"
            );
        }
    }

    #[test]
    fn client_greys_out_show_file_items() {
        for action in [
            MenuAction::New,
            MenuAction::Open,
            MenuAction::Save,
            MenuAction::SaveAs,
            MenuAction::SaveStartingPoint,
            MenuAction::ClearStartingPoint,
        ] {
            assert!(CLIENT_DISABLED_MENU_ACTIONS.contains(&action), "{action:?}");
        }
    }
}
