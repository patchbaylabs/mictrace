//! Setup wizard (spec/05-desktop-ui.md §5.13, TODO X.48): a full-window
//! takeover, opened from the start screen's New show…/Connect to a
//! server… (§5.14, `start_screen.rs`) or the Window menu, walking an operator through Server/Client mode, connection,
//! I/O + telemetry (server) or output (client), actors, and saving the
//! show, ending on a summary screen with a single launch action.
//!
//! ## Split, same convention as every other panel module here
//!
//! Pure flow state (which screen, which mode, the rail/footer/labels that
//! follow from them) and a handful of presentational helpers that need no
//! `MictraceApp` internals (Welcome/Load/Mode/Save-fields/Ready) live here,
//! unit-tested without an `egui::Context` — same split
//! `network_settings.rs`/`connect_window.rs`/`telemetry_scan.rs` already
//! establish. The screens that embed a *real* app panel (bind interfaces,
//! devices, telemetry scan, the patch editor, the actor library, mDNS
//! browse rows, an output-device picker) are composed directly in `app.rs`,
//! exactly like every other deferred-viewport call site in this crate —
//! they need `&mut self` access to `MictraceApp`'s `Arc<Mutex<..>>` project
//! state and its existing save/connect/audio-start methods, which this
//! module deliberately has no reason to know about.
//!
//! ## Why this isn't a deferred viewport
//!
//! Unlike Settings/Patch Editor/Actor Library, the wizard renders in the
//! **main** viewport (`app.rs`'s `render_root`, before the menu bar and
//! grid) rather than a separate OS window — spec/05 §5.13 calls it a
//! "full-window takeover", and a first-run operator has nothing else to
//! look at yet anyway. That means none of the `Arc<Mutex<..>>`-cloned-into-
//! a-`'static`-closure machinery every other panel module's app.rs call
//! site needs applies here: `render_setup_wizard` runs in ordinary
//! `&mut self` context, so it can lock `self.channels`/`self.patch`/etc.
//! and call `self.start_audio()`/`self.write_show_to()`/etc. directly, the
//! same way the toolbar already does.
//!
//! ## Scope (deliberately narrower than the approved design mock)
//!
//! The mock this was translated from includes several features the app
//! doesn't have yet — Sidestage crew chat (TODO X.39-X.43), an mDNS
//! service-name/advertise toggle (announcing is unconditional today), a
//! static/regeneratable pairing code and a "require approval" toggle (the
//! real protocol generates a fresh six-digit code per unknown client,
//! spec/03 §3.1), the client's pairing-code entry field (that happens after
//! connecting, in the Connect window), a sample-rate select (device-
//! determined, not operator-chosen), a codec/stream-buffer/monitor-level/
//! solo-routing picker for client output (none of that is configurable —
//! client output is a fixed pipeline, `mictrace-server/src/client_output.rs`),
//! CSV cast import, and autosave controls (autosave itself runs always-on
//! with the spec's fixed 2 s debounce — `MictraceApp::poll_autosave_at` —
//! there are just no knobs for it). All omitted here; see TODO.md's X.48
//! entry for exactly which task owns each.

use std::path::PathBuf;

use crate::connect_window::MdnsBrowser;
use crate::patch_editor::PatchTab;
use crate::show_file::{self, ShowFile};
use crate::telemetry_scan::ScanPanel;

/// The smallest window the wizard is laid out for (spec/05 §5.13):
/// enforced as the OS window's minimum inner size for as long as the wizard
/// is active (`app.rs`'s `render_setup_wizard` sends it, and releases it
/// again when the wizard closes — the channel grid keeps its freedom to
/// shrink, e.g. a client tucked into a corner of a busy FOH display).
///
/// Width is the load-bearing number: 246 rail + 2×32 content margins + the
/// 700px the widest embedded panel (`settings::CONTENT_WIDTH`, which
/// Settings→Audio's tables are sized against) actually needs, rounded up a
/// hair. Below that the I/O step's panels clip at the window edge and the
/// content pane has to fall back to a horizontal scrollbar. Height just
/// keeps the footer and a useful amount of a step on screen at once.
pub const MIN_INNER_SIZE: egui::Vec2 = egui::vec2(1010.0, 640.0);

// ---------------------------------------------------------------------------
// Screens, mode, flow
// ---------------------------------------------------------------------------

/// Which screen of the wizard is showing. `Ready` is shared by both flows
/// (its content differs by [`WizardMode`], not by a separate variant here —
/// the mock's `ready` screen is likewise one id for both).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WizardScreen {
    Welcome,
    Load,
    Mode,
    ServerConnection,
    ServerIo,
    Actors,
    Save,
    ClientConnection,
    ClientOutput,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardMode {
    Server,
    Client,
}

/// The Server flow's rail, in order (spec/05 §5.13).
pub const SERVER_FLOW: [WizardScreen; 5] = [
    WizardScreen::ServerConnection,
    WizardScreen::ServerIo,
    WizardScreen::Actors,
    WizardScreen::Save,
    WizardScreen::Ready,
];
/// The Client flow's rail — shorter, and with no skippable step (unlike
/// Server's Actors step).
pub const CLIENT_FLOW: [WizardScreen; 3] = [
    WizardScreen::ClientConnection,
    WizardScreen::ClientOutput,
    WizardScreen::Ready,
];

/// The active flow for `mode` — Client's shorter three-step rail, or
/// Server's five-step one. `None` (no mode chosen yet, i.e. still on Welcome
/// /Load/Mode) reads as Server: those three screens never show a rail at all
/// ([`shows_rail`]), so the choice is moot, but every flow-indexing helper
/// below needs *some* answer rather than an `Option` threaded through each
/// one.
pub fn flow_for(mode: Option<WizardMode>) -> &'static [WizardScreen] {
    match mode {
        Some(WizardMode::Client) => &CLIENT_FLOW,
        _ => &SERVER_FLOW,
    }
}

/// The rail label for a flow step. Empty for the three non-flow screens
/// (Welcome/Load/Mode never show a rail).
pub fn step_label(screen: WizardScreen) -> &'static str {
    match screen {
        WizardScreen::ServerConnection | WizardScreen::ClientConnection => "Connection",
        WizardScreen::ServerIo => "I/O & telemetry",
        WizardScreen::Actors => "Actor library",
        WizardScreen::Save => "Save show",
        WizardScreen::ClientOutput => "Output",
        WizardScreen::Ready => "Finish",
        WizardScreen::Welcome | WizardScreen::Load | WizardScreen::Mode => "",
    }
}

/// Whether `screen` is one of the flow's own steps (drives [`shows_rail`]
/// and the footer's step counter).
fn flow_index(screen: WizardScreen, mode: Option<WizardMode>) -> Option<usize> {
    flow_for(mode).iter().position(|s| *s == screen)
}

/// The screen `next()` (Next/Skip/Continue/Open show/Finish — one button,
/// one handler, matching the design mock's script) lands on from `screen`.
/// The *side effect* attached to a particular screen's Next (opening the
/// picked show on Load, writing the show file on Save) is not this
/// function's job — `app.rs`'s click handler runs that first and only calls
/// this for the screens with no side effect, or after the side effect
/// succeeds.
pub fn next_screen(screen: WizardScreen, mode: Option<WizardMode>) -> WizardScreen {
    match screen {
        WizardScreen::Welcome | WizardScreen::Load => WizardScreen::Mode,
        WizardScreen::Mode => match mode {
            Some(WizardMode::Client) => WizardScreen::ClientConnection,
            _ => WizardScreen::ServerConnection,
        },
        _ => match flow_index(screen, mode) {
            Some(i) if i + 1 < flow_for(mode).len() => flow_for(mode)[i + 1],
            _ => screen,
        },
    }
}

/// The screen `back()` lands on from `screen`. `loaded` is whether a show
/// was opened on the Load screen this session (Mode's back target is Load
/// if so, Welcome otherwise — mirrors the mock's script exactly).
pub fn back_screen(screen: WizardScreen, mode: Option<WizardMode>, loaded: bool) -> WizardScreen {
    match screen {
        WizardScreen::Mode => {
            if loaded {
                WizardScreen::Load
            } else {
                WizardScreen::Welcome
            }
        }
        WizardScreen::Load | WizardScreen::Welcome => WizardScreen::Welcome,
        _ => match flow_index(screen, mode) {
            Some(0) => WizardScreen::Mode,
            Some(i) => flow_for(mode)[i - 1],
            None => screen,
        },
    }
}

/// Whether Back from `screen` leaves the wizard for the start screen
/// instead of moving within it: on the screen the start screen opened it at
/// (`entry`). Back never walks into screens that path skipped — Welcome, or
/// Mode for Connect to a server…, whose mode was chosen by the button.
pub fn back_leaves_for_start_screen(screen: WizardScreen, entry: Option<WizardScreen>) -> bool {
    entry == Some(screen)
}

/// The left rail only shows during flow steps — not Welcome/Load/Mode,
/// which have nothing to number yet (no mode chosen, or mode chosen but no
/// flow entered).
pub fn shows_rail(screen: WizardScreen) -> bool {
    !matches!(
        screen,
        WizardScreen::Welcome | WizardScreen::Load | WizardScreen::Mode
    )
}

/// The footer (Back/counter/Skip/Next) hides only on the terminal Ready
/// screen, which has its own Launch/"Run setup again" row instead.
pub fn shows_footer(screen: WizardScreen) -> bool {
    screen != WizardScreen::Ready
}

/// Footer step counter: "STEP n OF m" during a flow, "MODE" on the Mode
/// screen, "START" on Welcome/Load.
pub fn counter_text(screen: WizardScreen, mode: Option<WizardMode>) -> String {
    match screen {
        WizardScreen::Welcome | WizardScreen::Load => "START".to_string(),
        WizardScreen::Mode => "MODE".to_string(),
        _ => match flow_index(screen, mode) {
            Some(i) => format!("STEP {} OF {}", i + 1, flow_for(mode).len()),
            None => String::new(),
        },
    }
}

/// The Next button's label: "Continue" on Welcome/Mode, "Open show" on
/// Load, "Finish" on the second-to-last flow step (the one right before
/// Ready), else "Next →".
pub fn next_label(screen: WizardScreen, mode: Option<WizardMode>) -> &'static str {
    match screen {
        WizardScreen::Welcome | WizardScreen::Mode => "Continue",
        WizardScreen::Load => "Open show",
        _ => match flow_index(screen, mode) {
            Some(i) if i + 2 == flow_for(mode).len() => "Finish",
            _ => "Next →",
        },
    }
}

/// Skip only ever shows on the Actors step (spec/05 §5.13) — the Client
/// flow has no skippable step, and every other Server step either has
/// nothing meaningful to skip (Connection, Save) or is itself already
/// optional in effect (I/O & telemetry — an unscanned rig just shows no RF,
/// same as skipping would).
pub fn can_skip(screen: WizardScreen) -> bool {
    screen == WizardScreen::Actors
}

/// Whether Next is disabled on `screen` — Mode until a card is picked, Load
/// until there's something in the recents list to open. Every other screen
/// has no hard gate (an empty Actors step, an unset device, an unfilled
/// Save field are all left for `app.rs`'s click handler to react to, not a
/// disabled button — e.g. an empty Save field surfaces its own inline
/// error rather than silently refusing the click).
pub fn next_disabled(screen: WizardScreen, mode: Option<WizardMode>, has_recents: bool) -> bool {
    match screen {
        WizardScreen::Mode => mode.is_none(),
        WizardScreen::Load => !has_recents,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Rail
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailStepState {
    /// Visited already — a `✓` mark, clickable to jump back.
    Done,
    /// The screen on display right now.
    Current,
    /// Not reached yet — outlined, not clickable (spec/05 §5.13: "click
    /// navigates only to steps ≤ current index").
    Future,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailStep {
    pub screen: WizardScreen,
    pub label: &'static str,
    pub state: RailStepState,
}

/// The rail's rows for the active flow, given the screen currently showing.
pub fn rail_steps(screen: WizardScreen, mode: Option<WizardMode>) -> Vec<RailStep> {
    let flow = flow_for(mode);
    let current = flow_index(screen, mode).unwrap_or(0);
    flow.iter()
        .enumerate()
        .map(|(i, &s)| RailStep {
            screen: s,
            label: step_label(s),
            state: match i.cmp(&current) {
                std::cmp::Ordering::Less => RailStepState::Done,
                std::cmp::Ordering::Equal => RailStepState::Current,
                std::cmp::Ordering::Greater => RailStepState::Future,
            },
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Recent shows (Load screen)
// ---------------------------------------------------------------------------

/// One row in the Load screen's recents list.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentShowRow {
    pub path: PathBuf,
    /// The bundle's name — the `.mictrace` file's stem, which is exactly
    /// the folder name too (`show_file::bundle_show_path`'s invariant).
    pub name: String,
    pub channel_count: usize,
    /// "yesterday 19:04"-style relative label — precomputed once here
    /// rather than every frame, same reasoning as the channel count.
    pub when: String,
}

/// Builds the Load screen's recents list: every path
/// `show_file::recent_show_paths(machine)` still points at a real, loadable file,
/// each with its channel count and a relative "when" label — read **once**,
/// when the operator navigates to the Load screen (`app.rs`'s `wizard_go`),
/// never per frame (opening and JSON-parsing up to
/// `machine_settings::MAX_RECENT_SHOWS`-worth of show files on every repaint
/// would be wasteful and, on a slow disk, visibly janky).
///
/// A gone or unreadable file is silently skipped, not shown as an error row
/// — a stale recents entry (the show got moved, renamed, or deleted) is
/// expected wear on this list, not a fault to report.
pub fn build_recent_show_rows(
    machine: &mictrace_core::machine_settings::MachineSettings,
    now_unix_s: u64,
) -> Vec<RecentShowRow> {
    show_file::recent_show_paths(machine)
        .into_iter()
        .filter(|path| path.is_file())
        .filter_map(|path| {
            let show = ShowFile::load(&path).ok()?;
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("show")
                .to_string();
            let when = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| crate::network_settings::relative_time_label(d.as_secs(), now_unix_s))
                .unwrap_or_else(|| "unknown".to_string());
            Some(RecentShowRow {
                channel_count: show.project.channels.len(),
                name,
                when,
                path,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Finish screen summary
// ---------------------------------------------------------------------------

/// One key/value row on the Ready screen, with an "edit" link back to the
/// screen that owns the value.
#[derive(Debug, Clone, PartialEq)]
pub struct SummaryRow {
    pub key: &'static str,
    pub value: String,
    pub edit_target: WizardScreen,
}

/// The Server flow's Finish-screen summary values, precomputed by
/// `app.rs` from live app state so this struct (and [`Self::rows`]) stays
/// pure and unit-testable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerSummary {
    /// "All interfaces · :48620" or "en0, wlan0 · :48620".
    pub bind: String,
    /// "Focusrite Rednet PCIeNX · 256 buffer" or similar.
    pub devices: String,
    /// "N receivers mapped" or "not scanned — grid will show no RF".
    pub telemetry: String,
    /// "N actor(s)" or "skipped — add from the grid".
    pub cast: String,
    /// The `.mictrace` file name.
    pub show_file: String,
}

impl ServerSummary {
    pub fn rows(&self) -> Vec<SummaryRow> {
        vec![
            SummaryRow {
                key: "MODE",
                value: "Server".to_string(),
                edit_target: WizardScreen::Mode,
            },
            SummaryRow {
                key: "BIND",
                value: self.bind.clone(),
                edit_target: WizardScreen::ServerConnection,
            },
            SummaryRow {
                key: "DEVICES",
                value: self.devices.clone(),
                edit_target: WizardScreen::ServerIo,
            },
            SummaryRow {
                key: "TELEMETRY",
                value: self.telemetry.clone(),
                edit_target: WizardScreen::ServerIo,
            },
            SummaryRow {
                key: "CAST",
                value: self.cast.clone(),
                edit_target: WizardScreen::Actors,
            },
            SummaryRow {
                key: "SHOW FILE",
                value: self.show_file.clone(),
                edit_target: WizardScreen::Save,
            },
        ]
    }
}

/// The Client flow's Finish-screen summary values — same precomputed-by-
/// `app.rs` shape as [`ServerSummary`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientSummary {
    /// "10.20.4.12:48620" or "not selected".
    pub server: String,
    /// The output device's label.
    pub output: String,
}

impl ClientSummary {
    pub fn rows(&self) -> Vec<SummaryRow> {
        vec![
            SummaryRow {
                key: "MODE",
                value: "Client".to_string(),
                edit_target: WizardScreen::Mode,
            },
            SummaryRow {
                key: "SERVER",
                value: self.server.clone(),
                edit_target: WizardScreen::ClientConnection,
            },
            SummaryRow {
                key: "OUTPUT",
                value: self.output.clone(),
                edit_target: WizardScreen::ClientOutput,
            },
        ]
    }
}

// ---------------------------------------------------------------------------
// Wizard state
// ---------------------------------------------------------------------------

/// The wizard's own state, owned by `MictraceApp` for exactly as long as
/// it's active (`app.rs`'s `Option<SetupWizardState>` field — `None` means
/// inactive). Everything the wizard *edits* (the show's channels, patch,
/// telemetry sources/bindings and actor library draft; this machine's
/// network listen and audio settings) stays on `MictraceApp`'s own
/// fields — this struct is only the wizard's own transient UI state: which
/// screen, which mode, and each step's scratch (recents cache, the mDNS
/// browser, manual-entry text, the Save screen's file-name/folder fields).
pub struct SetupWizardState {
    pub screen: WizardScreen,
    pub mode: Option<WizardMode>,
    /// Set once the operator picked a show on the Load screen — drives
    /// [`back_screen`]'s Mode → Load-or-Welcome branch and the rail
    /// footer's "SHOW FILE" line before a wizard-driven save has happened.
    pub loaded_show_name: Option<String>,

    // --- Load screen ---
    /// Built once, when the operator navigates to this screen
    /// ([`build_recent_show_rows`]'s doc comment) — never rebuilt per
    /// frame.
    pub recents: Vec<RecentShowRow>,
    pub load_pick: usize,

    // --- Server I/O & telemetry ---
    pub patch_tab: PatchTab,
    pub scan_panel: ScanPanel,

    // --- Client connection ---
    /// Owned directly here (not `Arc<Mutex<..>>`) — the wizard renders in
    /// the main viewport under ordinary `&mut self` access, so it can poll
    /// this the same way `app.rs`'s real Connect window polls its own copy
    /// from `&mut self` context, never from inside a deferred-viewport
    /// closure (`connect_window::MdnsBrowser`'s own doc comment).
    pub mdns_browser: Option<MdnsBrowser>,
    pub manual_host: String,
    pub connect_error: Option<String>,

    // --- Save screen ---
    pub file_name: String,
    pub folder: String,
    pub save_error: Option<String>,

    /// Whether this wizard has already pushed [`MIN_INNER_SIZE`] onto the
    /// OS window (the min-size constraint plus, if the window was smaller
    /// at the time, a one-shot grow to fit). Once per wizard, not per
    /// frame: re-sending the grow every frame would fight the operator the
    /// moment they tried to make the window *larger* than the minimum.
    pub window_sized: bool,

    /// The screen the start screen (spec/05 §5.14) opened this wizard at;
    /// `None` when the Window menu opened it. Back from that screen returns
    /// to the start screen ([`back_leaves_for_start_screen`]).
    pub start_screen_entry: Option<WizardScreen>,
    /// Set by a Back that should leave the wizard for the start screen
    /// (see [`back_leaves_for_start_screen`]); `app.rs` acts on it once
    /// the frame finishes.
    pub back_to_start: bool,
}

impl SetupWizardState {
    /// A freshly (re)started wizard, always at Welcome — both the initial
    /// activation on a fresh install and "Run setup again" build one of
    /// these from scratch, so there's exactly one place that decides what
    /// a blank wizard looks like.
    pub fn new() -> Self {
        Self {
            screen: WizardScreen::Welcome,
            mode: None,
            loaded_show_name: None,
            recents: Vec::new(),
            load_pick: 0,
            patch_tab: PatchTab::default(),
            scan_panel: ScanPanel::default(),
            mdns_browser: None,
            manual_host: String::new(),
            connect_error: None,
            file_name: "show".to_string(),
            folder: String::new(),
            save_error: None,
            window_sized: false,
            start_screen_entry: None,
            back_to_start: false,
        }
    }

    /// The wizard as the start screen opens it: already past Welcome, at
    /// Mode for New show… (`None`), or at the Client connection step with
    /// Client mode chosen for Connect to a server….
    pub fn from_start_screen(mode: Option<WizardMode>) -> Self {
        let screen = match mode {
            Some(WizardMode::Client) => WizardScreen::ClientConnection,
            _ => WizardScreen::Mode,
        };
        Self {
            screen,
            mode,
            start_screen_entry: Some(screen),
            ..Self::new()
        }
    }
}

impl Default for SetupWizardState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- flow transitions ---------------------------------------------

    #[test]
    fn welcome_and_load_both_advance_to_mode() {
        assert_eq!(next_screen(WizardScreen::Welcome, None), WizardScreen::Mode);
        assert_eq!(next_screen(WizardScreen::Load, None), WizardScreen::Mode);
    }

    #[test]
    fn mode_advances_into_the_flow_matching_the_chosen_mode() {
        assert_eq!(
            next_screen(WizardScreen::Mode, Some(WizardMode::Server)),
            WizardScreen::ServerConnection
        );
        assert_eq!(
            next_screen(WizardScreen::Mode, Some(WizardMode::Client)),
            WizardScreen::ClientConnection
        );
    }

    #[test]
    fn server_flow_advances_through_every_step_in_order() {
        let mode = Some(WizardMode::Server);
        assert_eq!(
            next_screen(WizardScreen::ServerConnection, mode),
            WizardScreen::ServerIo
        );
        assert_eq!(
            next_screen(WizardScreen::ServerIo, mode),
            WizardScreen::Actors
        );
        assert_eq!(next_screen(WizardScreen::Actors, mode), WizardScreen::Save);
        assert_eq!(next_screen(WizardScreen::Save, mode), WizardScreen::Ready);
    }

    #[test]
    fn client_flow_advances_through_every_step_in_order() {
        let mode = Some(WizardMode::Client);
        assert_eq!(
            next_screen(WizardScreen::ClientConnection, mode),
            WizardScreen::ClientOutput
        );
        assert_eq!(
            next_screen(WizardScreen::ClientOutput, mode),
            WizardScreen::Ready
        );
    }

    #[test]
    fn next_on_the_terminal_ready_screen_is_a_no_op() {
        assert_eq!(
            next_screen(WizardScreen::Ready, Some(WizardMode::Server)),
            WizardScreen::Ready
        );
        assert_eq!(
            next_screen(WizardScreen::Ready, Some(WizardMode::Client)),
            WizardScreen::Ready
        );
    }

    #[test]
    fn back_from_mode_goes_to_load_only_if_a_show_was_loaded() {
        assert_eq!(
            back_screen(WizardScreen::Mode, None, true),
            WizardScreen::Load
        );
        assert_eq!(
            back_screen(WizardScreen::Mode, None, false),
            WizardScreen::Welcome
        );
    }

    #[test]
    fn back_from_the_entry_screen_leaves_for_the_start_screen() {
        let new_show = SetupWizardState::from_start_screen(None);
        assert!(back_leaves_for_start_screen(
            WizardScreen::Mode,
            new_show.start_screen_entry
        ));
        // Connect to a server… never showed Mode, so Back skips it too.
        let connect = SetupWizardState::from_start_screen(Some(WizardMode::Client));
        assert!(back_leaves_for_start_screen(
            WizardScreen::ClientConnection,
            connect.start_screen_entry
        ));
        assert!(!back_leaves_for_start_screen(
            WizardScreen::ClientOutput,
            connect.start_screen_entry
        ));
        // Opened from the Window menu: Back always stays in the wizard.
        assert!(!back_leaves_for_start_screen(WizardScreen::Mode, None));
    }

    #[test]
    fn the_start_screen_opens_the_wizard_past_welcome() {
        let new_show = SetupWizardState::from_start_screen(None);
        assert_eq!(new_show.screen, WizardScreen::Mode);
        assert_eq!(new_show.mode, None);
        assert_eq!(new_show.start_screen_entry, Some(WizardScreen::Mode));

        let connect = SetupWizardState::from_start_screen(Some(WizardMode::Client));
        assert_eq!(connect.screen, WizardScreen::ClientConnection);
        assert_eq!(connect.mode, Some(WizardMode::Client));
    }

    #[test]
    fn back_from_load_always_goes_to_welcome() {
        assert_eq!(
            back_screen(WizardScreen::Load, None, true),
            WizardScreen::Welcome
        );
    }

    #[test]
    fn back_from_the_first_flow_step_goes_to_mode() {
        assert_eq!(
            back_screen(
                WizardScreen::ServerConnection,
                Some(WizardMode::Server),
                false
            ),
            WizardScreen::Mode
        );
        assert_eq!(
            back_screen(
                WizardScreen::ClientConnection,
                Some(WizardMode::Client),
                false
            ),
            WizardScreen::Mode
        );
    }

    #[test]
    fn back_walks_the_flow_backward_one_step_at_a_time() {
        let mode = Some(WizardMode::Server);
        assert_eq!(
            back_screen(WizardScreen::Save, mode, false),
            WizardScreen::Actors
        );
        assert_eq!(
            back_screen(WizardScreen::Actors, mode, false),
            WizardScreen::ServerIo
        );
        assert_eq!(
            back_screen(WizardScreen::ServerIo, mode, false),
            WizardScreen::ServerConnection
        );
    }

    #[test]
    fn next_and_back_are_inverse_across_the_whole_server_flow() {
        let mode = Some(WizardMode::Server);
        for &screen in &SERVER_FLOW[..SERVER_FLOW.len() - 1] {
            let forward = next_screen(screen, mode);
            assert_eq!(
                back_screen(forward, mode, false),
                screen,
                "back(next({screen:?})) should return to {screen:?}"
            );
        }
    }

    #[test]
    fn next_and_back_are_inverse_across_the_whole_client_flow() {
        let mode = Some(WizardMode::Client);
        for &screen in &CLIENT_FLOW[..CLIENT_FLOW.len() - 1] {
            let forward = next_screen(screen, mode);
            assert_eq!(back_screen(forward, mode, false), screen);
        }
    }

    // --- rail click clamping -------------------------------------------

    #[test]
    fn rail_marks_visited_current_and_future_steps_correctly() {
        let mode = Some(WizardMode::Server);
        let steps = rail_steps(WizardScreen::Actors, mode);
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0].state, RailStepState::Done); // Connection
        assert_eq!(steps[1].state, RailStepState::Done); // I/O
        assert_eq!(steps[2].state, RailStepState::Current); // Actors
        assert_eq!(steps[3].state, RailStepState::Future); // Save
        assert_eq!(steps[4].state, RailStepState::Future); // Ready
    }

    #[test]
    fn rail_click_is_only_meaningful_for_done_or_current_steps() {
        // The pure rail data marks which steps are clickable; `app.rs`'s
        // click handler is expected to check `state != Future` before
        // acting on a click — this test pins the data those checks read.
        let steps = rail_steps(WizardScreen::ServerIo, Some(WizardMode::Server));
        let clickable: Vec<WizardScreen> = steps
            .iter()
            .filter(|s| s.state != RailStepState::Future)
            .map(|s| s.screen)
            .collect();
        assert_eq!(
            clickable,
            vec![WizardScreen::ServerConnection, WizardScreen::ServerIo]
        );
    }

    #[test]
    fn client_rail_has_three_steps() {
        let steps = rail_steps(WizardScreen::ClientConnection, Some(WizardMode::Client));
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].label, "Connection");
        assert_eq!(steps[1].label, "Output");
        assert_eq!(steps[2].label, "Finish");
    }

    // --- labels / counter ------------------------------------------------

    #[test]
    fn next_label_matches_the_mocks_script() {
        let mode = Some(WizardMode::Server);
        assert_eq!(next_label(WizardScreen::Welcome, None), "Continue");
        assert_eq!(next_label(WizardScreen::Mode, mode), "Continue");
        assert_eq!(next_label(WizardScreen::Load, None), "Open show");
        assert_eq!(next_label(WizardScreen::ServerConnection, mode), "Next →");
        assert_eq!(next_label(WizardScreen::Save, mode), "Finish");
    }

    #[test]
    fn client_flows_second_to_last_step_is_also_labeled_finish() {
        let mode = Some(WizardMode::Client);
        assert_eq!(next_label(WizardScreen::ClientOutput, mode), "Finish");
        assert_eq!(next_label(WizardScreen::ClientConnection, mode), "Next →");
    }

    #[test]
    fn counter_text_reads_step_n_of_m_only_during_a_flow() {
        let mode = Some(WizardMode::Server);
        assert_eq!(counter_text(WizardScreen::Welcome, None), "START");
        assert_eq!(counter_text(WizardScreen::Load, None), "START");
        assert_eq!(counter_text(WizardScreen::Mode, mode), "MODE");
        assert_eq!(
            counter_text(WizardScreen::ServerConnection, mode),
            "STEP 1 OF 5"
        );
        assert_eq!(counter_text(WizardScreen::Ready, mode), "STEP 5 OF 5");
    }

    // --- mode gating -------------------------------------------------------

    #[test]
    fn next_is_disabled_on_mode_until_a_card_is_picked() {
        assert!(next_disabled(WizardScreen::Mode, None, true));
        assert!(!next_disabled(
            WizardScreen::Mode,
            Some(WizardMode::Server),
            true
        ));
        assert!(!next_disabled(
            WizardScreen::Mode,
            Some(WizardMode::Client),
            true
        ));
    }

    #[test]
    fn next_is_disabled_on_load_with_no_recents() {
        assert!(next_disabled(WizardScreen::Load, None, false));
        assert!(!next_disabled(WizardScreen::Load, None, true));
    }

    #[test]
    fn every_other_screen_never_disables_next() {
        for screen in [
            WizardScreen::Welcome,
            WizardScreen::ServerConnection,
            WizardScreen::ServerIo,
            WizardScreen::Actors,
            WizardScreen::Save,
            WizardScreen::ClientConnection,
            WizardScreen::ClientOutput,
            WizardScreen::Ready,
        ] {
            assert!(!next_disabled(screen, Some(WizardMode::Server), false));
        }
    }

    #[test]
    fn skip_only_appears_on_the_actors_step() {
        assert!(can_skip(WizardScreen::Actors));
        for screen in [
            WizardScreen::Welcome,
            WizardScreen::Load,
            WizardScreen::Mode,
            WizardScreen::ServerConnection,
            WizardScreen::ServerIo,
            WizardScreen::Save,
            WizardScreen::ClientConnection,
            WizardScreen::ClientOutput,
            WizardScreen::Ready,
        ] {
            assert!(!can_skip(screen));
        }
    }

    #[test]
    fn rail_and_footer_visibility_matches_the_mocks_script() {
        for screen in [
            WizardScreen::Welcome,
            WizardScreen::Load,
            WizardScreen::Mode,
        ] {
            assert!(!shows_rail(screen), "{screen:?} must not show a rail");
        }
        for screen in SERVER_FLOW {
            if screen == WizardScreen::Ready {
                assert!(!shows_footer(screen));
            } else {
                assert!(shows_footer(screen));
            }
            assert!(shows_rail(screen));
        }
    }

    // --- summary-row construction -------------------------------------

    #[test]
    fn server_summary_rows_carry_the_right_edit_targets() {
        let summary = ServerSummary {
            bind: "All interfaces · :48620".to_string(),
            devices: "Focusrite Rednet · 256".to_string(),
            telemetry: "3 receivers mapped".to_string(),
            cast: "4 actor(s)".to_string(),
            show_file: "into-the-woods.mictrace".to_string(),
        };
        let rows = summary.rows();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].key, "MODE");
        assert_eq!(rows[0].value, "Server");
        assert_eq!(rows[0].edit_target, WizardScreen::Mode);
        assert_eq!(rows[1].key, "BIND");
        assert_eq!(rows[1].value, "All interfaces · :48620");
        assert_eq!(rows[1].edit_target, WizardScreen::ServerConnection);
        assert_eq!(rows[3].key, "TELEMETRY");
        assert_eq!(rows[3].value, "3 receivers mapped");
        assert_eq!(rows[3].edit_target, WizardScreen::ServerIo);
        assert_eq!(rows[5].key, "SHOW FILE");
        assert_eq!(rows[5].edit_target, WizardScreen::Save);
    }

    #[test]
    fn client_summary_rows_carry_the_right_edit_targets() {
        let summary = ClientSummary {
            server: "10.20.4.12:48620".to_string(),
            output: "System default".to_string(),
        };
        let rows = summary.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].value, "Client");
        assert_eq!(rows[1].key, "SERVER");
        assert_eq!(rows[1].value, "10.20.4.12:48620");
        assert_eq!(rows[1].edit_target, WizardScreen::ClientConnection);
        assert_eq!(rows[2].key, "OUTPUT");
        assert_eq!(rows[2].edit_target, WizardScreen::ClientOutput);
    }

    // --- state constructor ------------------------------------------------

    #[test]
    fn a_fresh_wizard_state_starts_at_welcome_with_no_mode() {
        let state = SetupWizardState::new();
        assert_eq!(state.screen, WizardScreen::Welcome);
        assert_eq!(state.mode, None);
        assert_eq!(state.loaded_show_name, None);
        assert!(state.recents.is_empty());
        assert_eq!(state.file_name, "show");
    }
}
