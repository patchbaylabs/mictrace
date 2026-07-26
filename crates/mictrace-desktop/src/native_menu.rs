//! macOS-native menu bar via `muda`: the standard app menu (auto-labeled
//! with the running app's name by macOS itself, conventionally the
//! *first* menu attached) holding Quit, plus a "File" menu with New/Open/
//! Save/Save As — the same split every native Mac app uses, rather than
//! stuffing Quit into File.
//!
//! macOS-only for now: `muda`'s `Menu::init_for_nsapp()` attaches a menu bar
//! to the whole app with no window-handle plumbing needed, since macOS's
//! menu bar is process-global rather than per-window — Windows/Linux would
//! each need their own native window handle wired through `eframe`/`winit`,
//! which this codebase can't verify cross-platform in this environment yet.
//! Those platforms keep the in-window egui "File" menu (`app.rs`'s menu bar
//! code, `#[cfg(not(target_os = "macos"))]`) until that lands.
//!
//! `muda` menus/events only work on the main thread (its own documented
//! constraint) — `install()` must be called from the same thread
//! `eframe::run_native`'s builder closure runs on, which is the case calling
//! it from `MictraceApp::new()`.

use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};

/// Which native menu item was clicked, resolved from `MenuEvent`'s opaque
/// `MenuId` back to something `app.rs` can match on without depending on
/// `muda` types itself outside this module. No `Quit` variant: the app
/// menu's `PredefinedMenuItem::quit` calls macOS's native `terminate:`
/// directly (see `NativeMenu::install`'s doc comment) — the app never sees
/// a `MenuEvent` for it, so there's nothing for `poll()` to report.
///
/// `About` lives in the app menu, not File (the conventional macOS home for
/// it); `ActorLibrary` lives in a Window menu, the conventional macOS home
/// for "show me this window"; the rest are the File menu's items. They share
/// one enum because they share one `MenuEvent` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMenuAction {
    New,
    Open,
    Save,
    SaveAs,
    About,
    /// Window → Actor Library (spec/05 §5.11, TODO X.31) — the same window
    /// the toolbar's "Actors" button opens. Discoverability was the whole
    /// point of X.31, so it gets both entry points.
    ActorLibrary,
}

/// Owns every `Menu`/`Submenu`/`MenuItem` for as long as the native menu
/// bar exists — not just cosmetic bookkeeping. `muda` on macOS keeps its
/// click-dispatch state tied to these Rust wrapper objects; dropping them
/// after `install()` returns (this module's first cut did exactly that,
/// keeping only cloned `MenuId`s) leaves the still-attached native menu
/// items pointing at freed state, which crashed with an abort inside
/// `muda::platform_impl::platform::MenuItem::fire_menu_item_click` the
/// first time an operator actually clicked one, confirmed via a real click
/// and a macOS crash report rather than just a hunch. `muda`'s own examples
/// avoid this by holding every item as a struct field for the app's
/// lifetime, which is what this struct now does too.
pub struct NativeMenu {
    _menu: Menu,
    _app_menu: Submenu,
    _file_menu: Submenu,
    _window_menu: Submenu,
    _about_item: MenuItem,
    _new_item: MenuItem,
    _open_item: MenuItem,
    _save_item: MenuItem,
    _save_as_item: MenuItem,
    _actor_library_item: MenuItem,
    about_id: MenuId,
    new_id: MenuId,
    open_id: MenuId,
    save_id: MenuId,
    save_as_id: MenuId,
    actor_library_id: MenuId,
}

impl NativeMenu {
    /// Builds the menu bar and attaches it to the running app. Must be
    /// called exactly once, from the main thread, before the first frame.
    /// Unused in `cfg(test)` builds — `app.rs`'s `install_native_menu`
    /// skips calling this under `cfg(test)` (`muda` requires the real
    /// process main thread, which the test harness isn't).
    #[cfg_attr(test, allow(dead_code))]
    pub fn install() -> Self {
        // The app menu: macOS renders its title as the running app's own
        // name regardless of the string given here, but only if it's the
        // *first* submenu appended to the menu bar (matches `muda`'s own
        // winit example) — `PredefinedMenuItem::quit` wires the OS-native
        // "Quit <app>" behavior/shortcut (⌘Q) with no event handling needed
        // on our end. "About mictrace" sits at the top, the conventional
        // macOS home for it, separated from Quit below; unlike Quit it's a
        // plain `MenuItem` we handle ourselves (poll → `FileMenuAction::About`)
        // so it can open our own window with the trademark disclaimer rather
        // than the system's standard about panel.
        let about_item = MenuItem::new("About mictrace", true, None);
        let app_menu = Submenu::with_items(
            "mictrace",
            true,
            &[
                &about_item,
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::quit(None),
            ],
        )
        .expect("building the app menu");

        let new_item = MenuItem::new(
            "New",
            true,
            Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyN)),
        );
        let open_item = MenuItem::new(
            "Open…",
            true,
            Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyO)),
        );
        let save_item = MenuItem::new(
            "Save",
            true,
            Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyS)),
        );
        let save_as_item = MenuItem::new(
            "Save As…",
            true,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyS,
            )),
        );

        let about_id = about_item.id().clone();
        let new_id = new_item.id().clone();
        let open_id = open_item.id().clone();
        let save_id = save_item.id().clone();
        let save_as_id = save_as_item.id().clone();

        let file_menu = Submenu::with_items(
            "File",
            true,
            &[
                &new_item,
                &open_item,
                &PredefinedMenuItem::separator(),
                &save_item,
                &save_as_item,
            ],
        )
        .expect("building the File submenu");

        // Window menu (spec/05 §5.11, TODO X.31). ⌘⇧A for the Actor
        // Library — ⌘A is the system Select All and must not be stolen.
        let actor_library_item = MenuItem::new(
            "Actor Library",
            true,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyA,
            )),
        );
        let actor_library_id = actor_library_item.id().clone();
        let window_menu = Submenu::with_items("Window", true, &[&actor_library_item])
            .expect("building the Window submenu");

        let menu = Menu::new();
        menu.append(&app_menu).expect("attaching the app menu");
        menu.append(&file_menu)
            .expect("attaching File to the menu bar");
        menu.append(&window_menu)
            .expect("attaching Window to the menu bar");
        menu.init_for_nsapp();

        Self {
            _menu: menu,
            _app_menu: app_menu,
            _file_menu: file_menu,
            _window_menu: window_menu,
            _about_item: about_item,
            _new_item: new_item,
            _open_item: open_item,
            _save_item: save_item,
            _save_as_item: save_as_item,
            _actor_library_item: actor_library_item,
            about_id,
            new_id,
            open_id,
            save_id,
            save_as_id,
            actor_library_id,
        }
    }

    /// Drains at most one pending native menu click per call — called once
    /// per egui frame from `app.rs`'s `ui()`, same "poll a queue each frame"
    /// shape as `pending_ui_commands`.
    pub fn poll(&self) -> Option<FileMenuAction> {
        let event = MenuEvent::receiver().try_recv().ok()?;
        Some(if event.id == self.about_id {
            FileMenuAction::About
        } else if event.id == self.new_id {
            FileMenuAction::New
        } else if event.id == self.open_id {
            FileMenuAction::Open
        } else if event.id == self.save_id {
            FileMenuAction::Save
        } else if event.id == self.save_as_id {
            FileMenuAction::SaveAs
        } else if event.id == self.actor_library_id {
            FileMenuAction::ActorLibrary
        } else {
            return None;
        })
    }
}
