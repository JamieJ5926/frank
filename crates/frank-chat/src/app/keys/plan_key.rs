use frank_tui_chat::plan_review::PlanKey;
use ratatui::crossterm::event::{KeyCode, KeyEvent};

/// The overlay's reading of one key press. The modifiers do not change it: old Frank's overlay
/// read the key code alone.
pub(super) fn plan_key_of(key: &KeyEvent) -> PlanKey {
    match key.code {
        KeyCode::Enter => PlanKey::Enter,
        KeyCode::Esc => PlanKey::Esc,
        KeyCode::Up => PlanKey::Up,
        KeyCode::Down => PlanKey::Down,
        KeyCode::PageUp => PlanKey::PageUp,
        KeyCode::PageDown => PlanKey::PageDown,
        KeyCode::Home => PlanKey::Top,
        KeyCode::End => PlanKey::Bottom,
        _ => PlanKey::Other,
    }
}
