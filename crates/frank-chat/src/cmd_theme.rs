//! `/theme`: the theme picker. Each row is a theme name, the highlighted row repaints the chat as
//! the cursor moves, Enter writes the `theme` setting, and Esc closes the picker and restores the
//! theme the chat had. The row shape and the marks are `/model`'s (`cmd_model.rs`), whose picker is
//! this one's precedent; pi's `ThemeSelectorComponent`
//! (packages/coding-agent/src/modes/interactive/components/theme-selector.ts@746d995) is the
//! preview-on-selection-change and cancel-callback shape.

use frank_theme::chat_theme::AUTO_THEME;
use frank_tui_chat::chat::SelectItem;

use super::cmd_model::{CURRENT_MARK, NOT_CURRENT_MARK};
use super::state::{ChatState, Pick, PickRow};

/// The picker's rows: `✓ name` on the theme the setting names, each valued by its name and
/// described by the look's `themeDescriptions` entry for it. The `auto` row is described by
/// `themeAutoDescription`, because its meaning is not a theme file, and `{theme}` in it is the
/// theme `auto` resolves to now (`auto_picks`), so a terminal that never answered shows `default`.
/// A theme with no entry has no description.
pub(super) fn rows(
    themes: &[String],
    current: &str,
    auto_picks: &str,
    texts: &frank_theme::chat_theme::Look,
) -> Vec<PickRow> {
    let auto_description = texts.theme_auto_description.replace("{theme}", auto_picks);
    themes
        .iter()
        .map(|name| {
            let description = if name == AUTO_THEME {
                Some(auto_description.clone())
            } else {
                texts.theme_descriptions.iter().find_map(|entry| {
                    entry
                        .split_once(": ")
                        .filter(|(theme, _)| theme == name)
                        .map(|(_, text)| text.to_owned())
                })
            };
            let mark = if name == current {
                CURRENT_MARK
            } else {
                NOT_CURRENT_MARK
            };
            PickRow {
                search: match &description {
                    Some(text) => format!("{name} {text}"),
                    None => name.clone(),
                },
                item: SelectItem {
                    hint: None,
                    directory: false,
                    value: name.clone(),
                    label: format!("{mark}{name}"),
                    description,
                },
                default: false,
                current: false,
            }
        })
        .collect()
}

/// Opens the picker over `themes`, highlighting `current`.
pub fn open(
    state: &mut ChatState,
    themes: &[String],
    current: &str,
    auto_picks: &str,
    max_visible: usize,
) {
    state.open_pick(
        Pick::Theme,
        rows(themes, current, auto_picks, state.texts()),
        String::new(),
        current.to_owned(),
        max_visible,
    );
}
