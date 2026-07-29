//! macOS-native menu bar via `muda`: the standard app menu (auto-labeled
//! with the running app's name by macOS itself, conventionally the
//! *first* menu attached) holding Quit, plus File (New/Open/Save/Save As),
//! Show (Patch Editor/Actors/Groups/Notebook — the show's own content) and
//! Window (Connect/Diagnostics — session/system surfaces) — the same split
//! every native Mac app uses, rather than stuffing Quit into File or
//! everything-that-opens-a-window into one undifferentiated menu.
//!
//! macOS-only for now: `muda`'s `Menu::init_for_nsapp()` attaches a menu bar
//! to the whole app with no window-handle plumbing needed, since macOS's
//! menu bar is process-global rather than per-window — Windows/Linux would
//! each need their own native window handle wired through `eframe`/`winit`,
//! which this codebase can't verify cross-platform in this environment yet.
//! Those platforms keep the in-window egui menu bar (`app.rs`'s menu bar
//! code, `#[cfg(not(target_os = "macos"))]`) until that lands.
//!
//! `muda` menus/events only work on the main thread (its own documented
//! constraint) — `install()` must be called from the same thread
//! `eframe::run_native`'s builder closure runs on, which is the case calling
//! it from `MictraceApp::new()`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};

/// Which native menu item was clicked, resolved from `MenuEvent`'s opaque
/// `MenuId` back to something `app.rs` can match on without depending on
/// `muda` types itself outside this module. No `Quit` variant: the app
/// menu's `PredefinedMenuItem::quit` calls macOS's native `terminate:`
/// directly (see `NativeMenu::install`'s doc comment) — the app never sees
/// a `MenuEvent` for it, so there's nothing for `poll()` to report.
///
/// `About` lives in the app menu, not File (the conventional macOS home for
/// it); `PatchEditor`/`ActorLibrary`/`Groups`/`Notebook` live in the Show
/// menu (the show's own content — all four are project state, and the three
/// that are server-mode-only are greyed via `sync_state` rather than split
/// into a separate menu); `Settings` lives in the app menu beside `About`,
/// the conventional macOS home for it; `Connect`/`Diagnostics` live in the
/// Window menu
/// (session/system surfaces, never mode-gated). They share one enum because
/// they share one `MenuEvent` stream. Named `MenuAction`, not `FileMenuAction`
/// — it outgrew "File" the moment Show/Window items joined it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    New,
    Open,
    Save,
    SaveAs,
    About,
    /// mictrace → Settings… (⌘,) — the macOS-conventional second entry
    /// point to the window the toolbar's ⚙ cog opens. *Opens*, never
    /// toggles, unlike every item below; see `install`'s comment on it.
    Settings,
    /// Show → Patch Editor (spec/05 §5.1) — the same window the toolbar's
    /// "Patch" button used to open. Server-mode only (a client holds no
    /// copy of the patch); `sync_state` greys the item rather than this
    /// arm silently ignoring the click.
    PatchEditor,
    /// Show → Actors (spec/05 §5.11, TODO X.31/X.46) — the same window the
    /// toolbar's "Actors" button used to open. Server-mode only, same
    /// reasoning as `PatchEditor`.
    ActorLibrary,
    /// Show → Groups (spec/05 §5.1) — a deferred-viewport window, same
    /// shape as `ActorLibrary` (moved off a docked sidebar panel per
    /// TODO.md's "pop up as separate windows" note). Server-mode only, same
    /// reasoning as `PatchEditor`.
    Groups,
    /// Show → Notebook (spec/05 §5.7) — same deferred-viewport move as
    /// `Groups`. Works in both modes, unlike the three above — sits below a
    /// separator in the Show menu rather than being grouped with them.
    Notebook,
    /// Window → Connect (spec/03 §3.1, TODO M4.4) — the same window the
    /// toolbar's "Connect" button used to open.
    Connect,
    /// Window → Diagnostics (spec/05 §5.9) — the same window the toolbar's
    /// "Diagnostics" button used to open.
    Diagnostics,
    /// Window → Setup wizard… (spec/05 §5.13, TODO X.48) — reopens the
    /// first-run setup wizard at Welcome, same as it shows automatically on
    /// a fresh install. A plain, non-checkable action like `Settings`
    /// above, not one of the six `CheckMenuItem` toggles: the wizard is a
    /// full-window takeover with its own internal flow state, not a window
    /// that's simply open-or-closed, so "is it checked" has no clean
    /// meaning — picking it always (re)starts the flow at Welcome.
    SetupWizard,
}

/// Snapshot of the six toggleable panels/windows the Show and Window menus'
/// check marks track, plus whether a client session is live — passed to
/// [`NativeMenu::sync_state`] once per frame so the native check marks read
/// the same as `app.rs`'s `show_*` booleans, and the three server-mode-only
/// Show items (Patch Editor, Actors, Groups) grey out exactly like their
/// former toolbar buttons did (`add_enabled(!client_mode)`).
pub struct MenuState {
    pub patch_editor_open: bool,
    pub actor_library_open: bool,
    pub groups_open: bool,
    pub notebook_open: bool,
    pub connect_open: bool,
    pub diagnostics_open: bool,
    pub client_mode: bool,
}

/// Owns every `Menu`/`Submenu`/`MenuItem`/`CheckMenuItem` for as long as the
/// native menu bar exists — not just cosmetic bookkeeping. `muda` on macOS
/// keeps its click-dispatch state tied to these Rust wrapper objects;
/// dropping them after `install()` returns (this module's first cut did
/// exactly that, keeping only cloned `MenuId`s) leaves the still-attached
/// native menu items pointing at freed state, which crashed with an abort
/// inside `muda::platform_impl::platform::MenuItem::fire_menu_item_click`
/// the first time an operator actually clicked one, confirmed via a real
/// click and a macOS crash report rather than just a hunch. `muda`'s own
/// examples avoid this by holding every item as a struct field for the
/// app's lifetime, which is what this struct now does too.
pub struct NativeMenu {
    _menu: Menu,
    _app_menu: Submenu,
    _file_menu: Submenu,
    _show_menu: Submenu,
    _window_menu: Submenu,
    _about_item: MenuItem,
    _settings_item: MenuItem,
    _setup_wizard_item: MenuItem,
    _new_item: MenuItem,
    _open_item: MenuItem,
    _save_item: MenuItem,
    _save_as_item: MenuItem,
    // The six checkable Show/Window items (spec/05 §5.1, TODO X.46) — every
    // one of them toggles a `bool` on `MictraceApp`, so a menu that doesn't
    // show which panels/windows are open is worse than the toolbar buttons
    // it replaces. Held as `CheckMenuItem`s (not `MenuItem`s) so
    // `sync_state` can call `set_checked`/`set_enabled` on the same objects
    // `install()` attached to the menu bar.
    //
    // Unprefixed, unlike every field above: those are held *only* to keep
    // `muda`'s click-dispatch state alive (see this struct's doc comment),
    // which is what the `_` says. These six are read every frame.
    patch_editor_item: CheckMenuItem,
    actor_library_item: CheckMenuItem,
    groups_item: CheckMenuItem,
    notebook_item: CheckMenuItem,
    connect_item: CheckMenuItem,
    diagnostics_item: CheckMenuItem,
    about_id: MenuId,
    settings_id: MenuId,
    setup_wizard_id: MenuId,
    new_id: MenuId,
    open_id: MenuId,
    save_id: MenuId,
    save_as_id: MenuId,
    patch_editor_id: MenuId,
    actor_library_id: MenuId,
    groups_id: MenuId,
    notebook_id: MenuId,
    connect_id: MenuId,
    diagnostics_id: MenuId,
    /// Clicks `muda` has handed us that `poll` hasn't drained yet, filled by
    /// the event handler `install` registers. See [`NativeMenu::install`]'s
    /// comment on why this exists instead of `MenuEvent::receiver()`.
    pending: Arc<Mutex<VecDeque<MenuId>>>,
    /// The root viewport's `egui::Context`, once [`attach_repaint`] has been
    /// given one — what lets a native menu click wake a *sleeping* egui.
    ///
    /// [`attach_repaint`]: NativeMenu::attach_repaint
    waker: Arc<Mutex<Option<egui::Context>>>,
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
        // plain `MenuItem` we handle ourselves (poll → `MenuAction::About`)
        // so it can open our own window with the trademark disclaimer rather
        // than the system's standard about panel.
        let about_item = MenuItem::new("About mictrace", true, None);
        // "Settings… ⌘," between About and Quit, each behind its own
        // separator — Apple's own layout, and ⌘, is reflexive enough on
        // macOS that leaving it unbound reads as a missing feature even
        // though the toolbar's ⚙ cog (`app.rs`'s `settings_button`) is right
        // there. The cog is still the primary entry point on every platform;
        // this is the macOS-conventional second one, which is why the
        // non-macOS egui fallback menu bar has no equivalent (there is no
        // app menu there to put it in, and Settings is not show content, so
        // it does not belong in Show/Window either).
        //
        // A plain `MenuItem` that *opens*, unlike the six `CheckMenuItem`
        // toggles in Show/Window: an item labelled with the ellipsis
        // convention ("this opens something") that silently closed the
        // window when you picked it a second time would be a small trap, and
        // Apple's own Settings items don't toggle. Closing stays with the
        // cog and the window's own close button.
        let settings_item = MenuItem::new(
            "Settings…",
            true,
            Some(Accelerator::new(Some(Modifiers::SUPER), Code::Comma)),
        );
        let settings_id = settings_item.id().clone();
        let app_menu = Submenu::with_items(
            "mictrace",
            true,
            &[
                &about_item,
                &PredefinedMenuItem::separator(),
                &settings_item,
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

        // Show menu (spec/05 §5.1, TODO X.46): the show's own content —
        // Patch Editor, Actors and Groups are all project state a client
        // holds no copy of (server-mode only, greyed via `sync_state`, same
        // "Server-mode only." disabled-hover convention the toolbar buttons
        // used); Notebook is show content too but works in both modes, so it
        // sits below a separator instead of being grouped with the other
        // three. All start unchecked/enabled here — `sync_state` (called
        // once per frame from `app.rs`) is what actually reflects
        // `MictraceApp`'s live state onto these items after `install()`.
        //
        // ⌘⇧A for Actors is preserved from when this lived in the Window
        // menu (TODO X.31) — ⌘A is the system Select All and must not be
        // stolen.
        let patch_editor_item = CheckMenuItem::new(
            "Patch Editor…",
            true,
            false,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyP,
            )),
        );
        let actor_library_item = CheckMenuItem::new(
            "Actors…",
            true,
            false,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyA,
            )),
        );
        let groups_item = CheckMenuItem::new(
            "Groups",
            true,
            false,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyG,
            )),
        );
        let notebook_item = CheckMenuItem::new(
            "Notebook",
            true,
            false,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyN,
            )),
        );

        let patch_editor_id = patch_editor_item.id().clone();
        let actor_library_id = actor_library_item.id().clone();
        let groups_id = groups_item.id().clone();
        let notebook_id = notebook_item.id().clone();

        let show_menu = Submenu::with_items(
            "Show",
            true,
            &[
                &patch_editor_item,
                &actor_library_item,
                &groups_item,
                &PredefinedMenuItem::separator(),
                &notebook_item,
            ],
        )
        .expect("building the Show submenu");

        // Window menu (spec/03 §3.1, spec/05 §5.9): session/system surfaces
        // that say nothing about the show's content and are never
        // mode-gated — the conventional macOS home for "show me this
        // window". Actor Library used to live here (TODO X.31) but is show
        // content, so it moved to Show above; Connect and Diagnostics are
        // what's left.
        let connect_item = CheckMenuItem::new(
            "Connect…",
            true,
            false,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyC,
            )),
        );
        let diagnostics_item = CheckMenuItem::new(
            "Diagnostics",
            true,
            false,
            Some(Accelerator::new(
                Some(Modifiers::SUPER | Modifiers::SHIFT),
                Code::KeyD,
            )),
        );
        let connect_id = connect_item.id().clone();
        let diagnostics_id = diagnostics_item.id().clone();
        // Setup wizard… (spec/05 §5.13, TODO X.48): reopens the first-run
        // wizard at Welcome. A plain `MenuItem`, not a `CheckMenuItem` like
        // Connect/Diagnostics above — see `MenuAction::SetupWizard`'s doc
        // comment for why "checked" has no clean meaning here. Sits below a
        // separator: it's a Window-menu-shaped surface (never mode-gated)
        // but conceptually distinct from "show me this live session
        // window", so it doesn't crowd the same visual group as
        // Connect/Diagnostics.
        let setup_wizard_item = MenuItem::new("Setup wizard…", true, None);
        let setup_wizard_id = setup_wizard_item.id().clone();
        let window_menu = Submenu::with_items(
            "Window",
            true,
            &[
                &connect_item,
                &diagnostics_item,
                &PredefinedMenuItem::separator(),
                &setup_wizard_item,
            ],
        )
        .expect("building the Window submenu");

        let menu = Menu::new();
        menu.append(&app_menu).expect("attaching the app menu");
        menu.append(&file_menu)
            .expect("attaching File to the menu bar");
        menu.append(&show_menu)
            .expect("attaching Show to the menu bar");
        menu.append(&window_menu)
            .expect("attaching Window to the menu bar");
        menu.init_for_nsapp();

        // Take delivery of clicks through our own queue plus a repaint
        // request, instead of `muda`'s default `MenuEvent::receiver()`
        // channel.
        //
        // The channel alone is a trap with an on-demand repainter like
        // egui/eframe: `poll()` only runs inside a frame, and a native menu
        // click happens with the pointer up in the *system* menu bar, not
        // over our window — so it generates no egui input and egui, quite
        // reasonably, doesn't repaint. The click then sits in the channel
        // until something unrelated wakes the app: the pointer wandering
        // back over the window, a running audio session's 30 Hz repaints, a
        // telemetry poll. That's exactly the reported symptom — instant when
        // a session is live or the mouse crosses the window, ~18 s when it
        // doesn't, never if the operator leaves the pointer where it was —
        // and it's why the in-window ⚙ cog always felt fast: clicking *it*
        // is itself the egui input that schedules the frame.
        //
        // A handler fixes it because it fires on `muda`'s own dispatch, with
        // no frame required: it queues the id and calls `request_repaint`,
        // which is what schedules the frame that `poll()` then runs in.
        //
        // Registered here, before the window can possibly be clicked, and
        // that ordering is load-bearing: `MenuEvent::send` resolves the
        // handler with `get_or_init(|| None)`, so the *first* event ever
        // sent permanently latches "no handler" if none is set yet, and
        // `set_event_handler`'s `let _ = OnceCell::set(..)` then fails
        // silently forever after. Set it late and menu clicks would go back
        // to the channel — with no compile error and no panic to notice.
        let pending: Arc<Mutex<VecDeque<MenuId>>> = Arc::new(Mutex::new(VecDeque::new()));
        let waker: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
        MenuEvent::set_event_handler(Some({
            let pending = Arc::clone(&pending);
            let waker = Arc::clone(&waker);
            move |event: MenuEvent| {
                pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push_back(event.id().clone());
                // `None` only between `install()` and `attach_repaint()`,
                // which is inside app construction — no menu bar is on
                // screen to click yet. The id is queued either way, so even
                // then nothing is lost; it just waits for the next frame.
                if let Some(ctx) = waker.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    ctx.request_repaint();
                }
            }
        }));

        Self {
            _menu: menu,
            _app_menu: app_menu,
            _file_menu: file_menu,
            _show_menu: show_menu,
            _window_menu: window_menu,
            _about_item: about_item,
            _settings_item: settings_item,
            _setup_wizard_item: setup_wizard_item,
            _new_item: new_item,
            _open_item: open_item,
            _save_item: save_item,
            _save_as_item: save_as_item,
            patch_editor_item,
            actor_library_item,
            groups_item,
            notebook_item,
            connect_item,
            diagnostics_item,
            about_id,
            settings_id,
            setup_wizard_id,
            new_id,
            open_id,
            save_id,
            save_as_id,
            patch_editor_id,
            actor_library_id,
            groups_id,
            notebook_id,
            connect_id,
            diagnostics_id,
            pending,
            waker,
        }
    }

    /// Gives the click handler the root viewport's `egui::Context`, so a
    /// native menu click can wake a sleeping egui instead of waiting for
    /// something else to schedule a frame (see `install`'s comment).
    ///
    /// Separate from `install` only because `MictraceApp::new` has no
    /// `Context` to hand it — `main.rs` calls this immediately afterwards,
    /// where `eframe`'s `CreationContext` does.
    #[cfg_attr(test, allow(dead_code))]
    pub fn attach_repaint(&self, ctx: &egui::Context) {
        *self.waker.lock().unwrap_or_else(|p| p.into_inner()) = Some(ctx.clone());
    }

    /// Drains at most one pending native menu click per call — called in a
    /// loop each egui frame from `app.rs`'s `render_root`, same "drain a
    /// queue each frame" shape as `pending_ui_commands`.
    ///
    /// Reads the queue `install`'s handler fills, not
    /// `MenuEvent::receiver()`; `install`'s comment has the why.
    pub fn poll(&self) -> Option<MenuAction> {
        let id = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()?;
        Some(if id == self.about_id {
            MenuAction::About
        } else if id == self.settings_id {
            MenuAction::Settings
        } else if id == self.new_id {
            MenuAction::New
        } else if id == self.open_id {
            MenuAction::Open
        } else if id == self.save_id {
            MenuAction::Save
        } else if id == self.save_as_id {
            MenuAction::SaveAs
        } else if id == self.patch_editor_id {
            MenuAction::PatchEditor
        } else if id == self.actor_library_id {
            MenuAction::ActorLibrary
        } else if id == self.groups_id {
            MenuAction::Groups
        } else if id == self.notebook_id {
            MenuAction::Notebook
        } else if id == self.connect_id {
            MenuAction::Connect
        } else if id == self.diagnostics_id {
            MenuAction::Diagnostics
        } else if id == self.setup_wizard_id {
            MenuAction::SetupWizard
        } else {
            return None;
        })
    }

    /// Reflects `MictraceApp`'s live state onto the Show/Window menus' check
    /// marks and enabled state — called once per frame from `app.rs`, right
    /// after `poll()`. This is what makes a native menu item behave like the
    /// toolbar buttons it replaced: without it, the check marks would freeze
    /// at whatever `install()` set them to (all unchecked) and Patch
    /// Editor/Actors/Groups would stay enabled in client mode with nothing
    /// behind them to open.
    ///
    /// `set_enabled`/`set_checked` both exist on `CheckMenuItem` (muda
    /// 0.19.3) and can be called every frame — unlike rebuilding the menu,
    /// this needs no `install()`-time knowledge of `client_mode`, which is
    /// what retires the old note here about a native menu item not being
    /// able to grey out conditionally: it can, once the items are
    /// `CheckMenuItem`s instead of plain `MenuItem`s.
    pub fn sync_state(&self, s: MenuState) {
        self.patch_editor_item.set_checked(s.patch_editor_open);
        self.actor_library_item.set_checked(s.actor_library_open);
        self.groups_item.set_checked(s.groups_open);
        self.notebook_item.set_checked(s.notebook_open);
        self.connect_item.set_checked(s.connect_open);
        self.diagnostics_item.set_checked(s.diagnostics_open);

        self.patch_editor_item.set_enabled(!s.client_mode);
        self.actor_library_item.set_enabled(!s.client_mode);
        self.groups_item.set_enabled(!s.client_mode);
    }
}
