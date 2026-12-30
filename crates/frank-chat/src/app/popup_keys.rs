use crate::input::InputBuffer;
use crate::keymap::{Action, ChatKeys};
use crate::state::{ChatState, Overlay};
use frank_settings::chat::ChatSettings;
use frank_tui::autocomplete::{AutocompleteProvider, CombinedAutocompleteProvider, CommandSpec};
use frank_tui_chat::chat::SelectList;

use super::Flow;

/// The provider behind the slash and `@` popups. The main composer and a lane tile build it here, so
/// both search files with the same `fd` settings.
pub(crate) fn file_provider(
    commands: Vec<CommandSpec>,
    cwd: String,
    chat: &ChatSettings,
    fd_missing: String,
) -> CombinedAutocompleteProvider {
    let mut provider = CombinedAutocompleteProvider::new(
        commands,
        cwd,
        (!chat.fd_path.is_empty()).then(|| chat.fd_path.clone()),
    );
    provider.set_file_limits(
        chat.fd_max_results,
        chat.fd_base_depth,
        chat.file_completion_max_items,
        chat.fd_poll_interval_ms,
    );
    provider.set_fd_missing_label(fd_missing);
    provider
}

/// Keys the open slash popup takes before the chat does. `None` leaves the key to the chat.
pub(crate) fn popup_key(
    state: &mut ChatState,
    input: &mut InputBuffer,
    keys: &ChatKeys,
    provider: &dyn AutocompleteProvider,
    id: &str,
    drawer: bool,
) -> Option<Flow> {
    // A popup opened for the other buffer is invisible to this one: the key is not the popup's,
    // so it falls through untouched and the popup waits for focus to return to its buffer.
    let foreign = match &state.overlay {
        Overlay::Complete { drawer: open, .. } | Overlay::Scanning { drawer: open, .. } => {
            *open != drawer
        }
        _ => false,
    };
    if foreign {
        return None;
    }
    if matches!(state.overlay, Overlay::Scanning { .. })
        && (keys.matches(Action::Interrupt, Some(id)) || keys.matches(Action::Quit, Some(id)))
    {
        state.cancel_scan();
        return Some(Flow::Continue);
    }
    let Overlay::Complete { list, prefix, .. } = &mut state.overlay else {
        return None;
    };
    if keys.matches(Action::Interrupt, Some(id)) || keys.matches(Action::Quit, Some(id)) {
        state.overlay = Overlay::Closed;
        return Some(Flow::Continue);
    }
    if keys.matches(Action::Send, Some(id)) {
        let is_file = prefix.starts_with('@');
        let command_line = input
            .lines()
            .first()
            .is_some_and(|line| line.trim_start().starts_with('/'));
        if !command_line || (!is_file && !completes_typed_name(list, prefix, input.lines())) {
            state.overlay = Overlay::Closed;
            return Some(Flow::Send);
        }
        // The row is picked into the input. A command that takes an argument waits for it.
        let takes_argument = list.selected().is_some_and(|row| row.hint.is_some());
        state.apply_overlay(input, provider);
        return Some(if is_file || takes_argument {
            Flow::Continue
        } else {
            Flow::Send
        });
    }
    match id {
        "tab" => state.apply_overlay(input, provider),
        "up" => list.move_up(),
        "down" => list.move_down(),
        _ => return None,
    }
    Some(Flow::Continue)
}

/// Whether Enter completes the highlighted row into the input. It does not when the input is a
/// command name the list holds as typed, which runs as typed, and not when the row only matches
/// the typed name as a fuzzy subsequence, which would run a command nobody typed. Argument
/// completions and prefix matches complete.
fn completes_typed_name(list: &SelectList, prefix: &str, lines: &[String]) -> bool {
    let typed = match (lines, prefix.strip_prefix('/')) {
        ([line], Some(name)) if line.trim() == prefix => name,
        _ => return true,
    };
    if list.contains_value(typed) {
        return false;
    }
    list.selected().is_some_and(|row| {
        let name = row.value.strip_prefix("skill:").unwrap_or(&row.value);
        name.starts_with(typed) || row.value.starts_with(typed)
    })
}
