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
    /// Transport: play/pause the replay cursor.
    TransportTogglePlay,
    /// Transport: seek the replay cursor to an absolute sample time and play
    /// from there (spec/02 §2.3: "scrubbing = seek + play"). Not key-bound —
    /// produced by clicks/drags on the strip's 5-min scrub bar, which go
    /// through this one command path like every other action (§5.10).
    TransportSeek(u64),
    /// Transport: export the current listen selection's replay audio to WAV
    /// (the strip's `[export]`, wired to M2.4's `export_wav`).
    TransportExport,
    /// Pin this session's replay ring files so a clean stop keeps them
    /// instead of deleting them (spec/02 §2.3: "deleted on clean exit unless
    /// the user pins them"). UI-side state like `TransportExport`, never a
    /// tick-thread command; meaningless (and disabled) under `--replay-ram`,
    /// where nothing can outlive the process. Not key-bound — produced by
    /// the strip's pin button, through the one command path (§5.10).
    ToggleReplayPin,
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
        egui::Key::E => Some(UiCommand::TransportExport),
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
        assert_eq!(
            command_for_key(egui::Key::E, none),
            Some(UiCommand::TransportExport)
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
