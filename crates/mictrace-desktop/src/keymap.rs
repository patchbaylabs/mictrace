//! Keyboard map (spec/05-desktop-ui.md §5.10): every UI action is a
//! `UiCommand` so keys, clicks, and (future) OSC/stream-deck control share one
//! path. Lives in one place from day one (TODO M1.8) rather than being
//! retrofitted once more actions exist.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommand {
    FocusNext,
    FocusPrev,
    ToggleSoloFocused,
    ToggleMultiFocused,
    ClearSelection,
    /// Arms/disarms grid Solo mode (spec/05 §5.2 rev. 2026-07-17, M3.16):
    /// while armed, a plain card click toggles that channel in the listen
    /// selection instead of opening its Timeline Window. Key `S`. Also
    /// produced by clicking the transport strip's Solo toggle
    /// (spec/05 §5.4).
    ToggleSoloMode,
    /// Clears the whole listen selection back to `ListenSelection::None`
    /// without touching whether Solo mode is armed (spec/05 §5.2: "⌥-click
    /// the toggle (or `⇧S`) clears all solos"). Key `⇧S`. Also produced by
    /// ⌥-clicking the transport strip's Solo toggle.
    ClearAllSolos,
    /// Transport (spec/05 §5.4): snap back to live.
    TransportLive,
    /// Transport: rewind 10 s and play (the strip's `<<10 s`).
    TransportJumpBack10s,
    /// Transport: step the replay cursor forward 10 s (the scrub window's
    /// `>>10 s`), clamped to the live edge. Not key-bound — only reachable
    /// via that button, unlike `TransportJumpBack10s`'s `R` key.
    TransportJumpForward10s,
    /// Transport: play/pause the replay cursor.
    TransportTogglePlay,
    /// Transport: seek the replay cursor to an absolute sample time and play
    /// from there (spec/02 §2.3: "scrubbing = seek + play"). Not key-bound —
    /// produced by clicks/drags on the strip's 5-min scrub bar, which go
    /// through this one command path like every other action (§5.10).
    TransportSeek(u64),
    /// Exclusive-solos an explicit channel, regardless of keyboard focus
    /// (unlike `ToggleSoloFocused`, which always acts on the focused card).
    /// Never toggles back off, even if that channel is already soloed —
    /// unlike a card click. Not key-bound — produced by clicking/dragging
    /// in a channel's waveform/scrub window (spec/05 §5.3): scrubbing there
    /// is meant to be click-a-moment-to-hear-it, so every click in that
    /// channel's own window keeps it audible rather than silencing it on
    /// alternating clicks.
    SoloChannel(u32),
    /// Closes the Patch Editor viewport. Not key-bound — produced when its
    /// deferred viewport closure observes `close_requested` (e.g. the
    /// native macOS red close button), since the closure can't flip
    /// `show_patch_editor` on `self` directly.
    ClosePatchEditor,
    /// Closes the Diagnostics viewport. Not key-bound — same
    /// `close_requested` path as `ClosePatchEditor`.
    CloseDiagnostics,
    /// Closes the About viewport. Not key-bound — same `close_requested`
    /// path as `ClosePatchEditor`.
    CloseAbout,
    /// Closes one channel's waveform/scrub window. Not key-bound — same
    /// `close_requested` path as `ClosePatchEditor`, scoped to the channel
    /// whose viewport was closed.
    CloseWaveformWindow(u32),
    /// Zeroes Diagnostics' input-xrun/output-slip/output-underrun counters
    /// (its own "Reset stats" button) — lets an operator clear a one-time
    /// startup burst without restarting the session. Not key-bound.
    ResetDiagnosticsCounters,
    /// Closes the Settings viewport. Not key-bound — same `close_requested`
    /// path as `ClosePatchEditor`.
    CloseSettings,
    /// Closes the Big LTC Window (spec/05 §5.5, M3.14). Not key-bound —
    /// same `close_requested` path as `ClosePatchEditor`, plus the window's
    /// own in-frame "✕" button (it's borderless, so there's no OS close
    /// control to rely on alone).
    CloseBigLtcWindow,
    /// Closes the Connect window (spec/03 §3.1, TODO M4.4). Not key-bound —
    /// same `close_requested` path as `ClosePatchEditor`.
    CloseConnectWindow,
    /// Opens the mic-asset history view (spec/05 §5.3, M5.8) for the given
    /// asset — produced by clicking the Timeline header's mic-asset chip.
    /// Not key-bound. The deferred-viewport closure that owns the chip can't
    /// flip `MictraceApp::mic_history_open` on `self` directly (the same
    /// constraint every other queued-here click works around), so this just
    /// carries the id across that boundary. Payload is a plain `u32` rather
    /// than `mictrace_core::mic_inventory::MicAssetId` so `keymap.rs` (like
    /// `SoloChannel(u32)`'s identical `ChannelId`-as-raw-`u32` choice above)
    /// doesn't need a `mictrace-core` import for one type alias — the two
    /// are the same primitive.
    OpenMicHistory(u32),
    /// Closes the mic-asset history viewport. Not key-bound — same
    /// `close_requested` path as `ClosePatchEditor`.
    CloseMicHistory,
}

/// Maps a key press to a `UiCommand`, or `None` if this key isn't bound.
pub fn command_for_key(key: egui::Key, modifiers: egui::Modifiers) -> Option<UiCommand> {
    match key {
        egui::Key::ArrowRight => Some(UiCommand::FocusNext),
        egui::Key::ArrowLeft => Some(UiCommand::FocusPrev),
        egui::Key::Tab if modifiers.shift => Some(UiCommand::FocusPrev),
        egui::Key::Tab => Some(UiCommand::FocusNext),
        egui::Key::Space | egui::Key::Enter if modifiers.command => {
            Some(UiCommand::ToggleMultiFocused)
        }
        egui::Key::Space | egui::Key::Enter => Some(UiCommand::ToggleSoloFocused),
        egui::Key::Escape => Some(UiCommand::ClearSelection),
        // Order matters: the shift-modified arm must be checked before the
        // bare `S` arm below it, or `⇧S` would always match the first
        // (unguarded) pattern instead.
        egui::Key::S if modifiers.shift => Some(UiCommand::ClearAllSolos),
        egui::Key::S => Some(UiCommand::ToggleSoloMode),
        egui::Key::L => Some(UiCommand::TransportLive),
        egui::Key::R => Some(UiCommand::TransportJumpBack10s),
        egui::Key::P => Some(UiCommand::TransportTogglePlay),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrow_keys_move_focus() {
        let none = egui::Modifiers::default();
        assert_eq!(
            command_for_key(egui::Key::ArrowRight, none),
            Some(UiCommand::FocusNext)
        );
        assert_eq!(
            command_for_key(egui::Key::ArrowLeft, none),
            Some(UiCommand::FocusPrev)
        );
    }

    #[test]
    fn tab_and_shift_tab_move_focus() {
        let none = egui::Modifiers::default();
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            command_for_key(egui::Key::Tab, none),
            Some(UiCommand::FocusNext)
        );
        assert_eq!(
            command_for_key(egui::Key::Tab, shift),
            Some(UiCommand::FocusPrev)
        );
    }

    #[test]
    fn space_solos_and_cmd_space_multi_listens() {
        let none = egui::Modifiers::default();
        let cmd = egui::Modifiers {
            command: true,
            ..Default::default()
        };
        assert_eq!(
            command_for_key(egui::Key::Space, none),
            Some(UiCommand::ToggleSoloFocused)
        );
        assert_eq!(
            command_for_key(egui::Key::Space, cmd),
            Some(UiCommand::ToggleMultiFocused)
        );
    }

    #[test]
    fn escape_clears_selection() {
        assert_eq!(
            command_for_key(egui::Key::Escape, egui::Modifiers::default()),
            Some(UiCommand::ClearSelection)
        );
    }

    #[test]
    fn transport_keys_map_to_transport_commands() {
        let none = egui::Modifiers::default();
        assert_eq!(
            command_for_key(egui::Key::L, none),
            Some(UiCommand::TransportLive)
        );
        assert_eq!(
            command_for_key(egui::Key::R, none),
            Some(UiCommand::TransportJumpBack10s)
        );
        assert_eq!(
            command_for_key(egui::Key::P, none),
            Some(UiCommand::TransportTogglePlay)
        );
    }

    #[test]
    fn s_arms_solo_mode_and_shift_s_clears_all_solos() {
        let none = egui::Modifiers::default();
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            command_for_key(egui::Key::S, none),
            Some(UiCommand::ToggleSoloMode)
        );
        assert_eq!(
            command_for_key(egui::Key::S, shift),
            Some(UiCommand::ClearAllSolos)
        );
    }

    #[test]
    fn unbound_key_returns_none() {
        assert_eq!(
            command_for_key(egui::Key::A, egui::Modifiers::default()),
            None
        );
    }
}
