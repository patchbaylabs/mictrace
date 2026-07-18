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
    /// is meant to be "click a moment, hear it" microphone-tracking-tool-style, so every
    /// click in that channel's own window keeps it audible rather than
    /// silencing it on alternating clicks.
    SoloChannel(u32),
    /// Closes the Patch Editor viewport. Not key-bound — produced when its
    /// deferred viewport closure observes `close_requested` (e.g. the
    /// native macOS red close button), since the closure can't flip
    /// `show_patch_editor` on `self` directly.
    ClosePatchEditor,
    /// Closes the Diagnostics viewport. Not key-bound — same
    /// `close_requested` path as `ClosePatchEditor`.
    CloseDiagnostics,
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
    fn unbound_key_returns_none() {
        assert_eq!(
            command_for_key(egui::Key::A, egui::Modifiers::default()),
            None
        );
    }
}
