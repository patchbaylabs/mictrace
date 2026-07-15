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
    fn unbound_key_returns_none() {
        assert_eq!(
            command_for_key(egui::Key::A, egui::Modifiers::default()),
            None
        );
    }
}
