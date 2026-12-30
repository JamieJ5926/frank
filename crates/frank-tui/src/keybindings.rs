//! Named keybinding registry for the terminal UI.
//!
//! A port of the TypeScript keybindings module at commit `746d995`.
//! Downstream code binds actions like `tui.editor.cursorUp` to one or more
//! canonical key ids (see [`crate::keys`]). A [`KeybindingsManager`] resolves
//! user overrides on top of the [`TUI_KEYBINDINGS`] defaults, reports
//! bindings that claim the same key, and matches raw terminal bytes against
//! an action.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::keys::{KeyId, matches_key};

/// One action's default keys plus the help text shown for it.
#[derive(Debug, Clone)]
pub struct KeybindingDefinition {
    /// Default keys for the action; empty means unbound by default.
    pub default_keys: Vec<KeyId>,
    /// Short help text for the action.
    pub description: &'static str,
}

/// User overrides: an action id maps to its replacement keys. `None` is not
/// representable here; an empty list disables the action, and omitting the
/// action keeps its defaults.
pub type KeybindingsConfig = Vec<(String, Vec<KeyId>)>;

fn normalize_keys(keys: &[KeyId]) -> Vec<KeyId> {
    let mut seen = Vec::new();
    let mut result = Vec::new();
    for key in keys {
        if !seen.contains(key) {
            seen.push(key.clone());
            result.push(key.clone());
        }
    }
    result
}

macro_rules! bindings {
    ($(($id:expr, $description:expr $(, $key:expr)* $(,)?)),* $(,)?) => {
        vec![$(
            (
                $id.to_string(),
                KeybindingDefinition {
                    default_keys: vec![$($key.to_string()),*],
                    description: $description,
                },
            )
        ),*]
    };
}

/// Every `tui.*` action the reference defines plus the `app.tree.*` tree-view actions, with default keys.
pub fn tui_keybindings() -> Vec<(String, KeybindingDefinition)> {
    bindings!(
        ("tui.editor.cursorUp", "Move cursor up", "up"),
        ("tui.editor.cursorDown", "Move cursor down", "down"),
        (
            "tui.editor.historyPrevious",
            "Select previous prompt history entry"
        ),
        ("tui.editor.historyNext", "Select next prompt history entry"),
        (
            "tui.editor.cursorLeft",
            "Move cursor left",
            "left",
            "ctrl+b"
        ),
        (
            "tui.editor.cursorRight",
            "Move cursor right",
            "right",
            "ctrl+f"
        ),
        (
            "tui.editor.cursorWordLeft",
            "Move cursor word left",
            "alt+left",
            "ctrl+left",
            "alt+b"
        ),
        (
            "tui.editor.cursorWordRight",
            "Move cursor word right",
            "alt+right",
            "ctrl+right",
            "alt+f"
        ),
        (
            "tui.editor.cursorLineStart",
            "Move to line start",
            "home",
            "ctrl+a"
        ),
        (
            "tui.editor.cursorLineEnd",
            "Move to line end",
            "end",
            "ctrl+e"
        ),
        (
            "tui.editor.jumpForward",
            "Jump forward to character",
            "ctrl+]"
        ),
        (
            "tui.editor.jumpBackward",
            "Jump backward to character",
            "ctrl+alt+]"
        ),
        ("tui.editor.pageUp", "Page up", "pageUp", "ctrl+pageUp"),
        (
            "tui.editor.pageDown",
            "Page down",
            "pageDown",
            "ctrl+pageDown"
        ),
        (
            "tui.editor.deleteCharBackward",
            "Delete character backward",
            "backspace"
        ),
        (
            "tui.editor.deleteCharForward",
            "Delete character forward",
            "delete",
            "ctrl+d"
        ),
        (
            "tui.editor.deleteWordBackward",
            "Delete word backward",
            "ctrl+w",
            "alt+backspace"
        ),
        (
            "tui.editor.deleteWordForward",
            "Delete word forward",
            "alt+d",
            "alt+delete"
        ),
        (
            "tui.editor.deleteToLineStart",
            "Delete to line start",
            "ctrl+u"
        ),
        ("tui.editor.deleteToLineEnd", "Delete to line end", "ctrl+k"),
        ("tui.editor.yank", "Yank", "ctrl+y"),
        ("tui.editor.yankPop", "Yank pop", "alt+y"),
        ("tui.editor.undo", "Undo", "ctrl+-"),
        (
            "tui.input.newLine",
            "Insert newline",
            "shift+enter",
            "ctrl+j"
        ),
        ("tui.input.submit", "Submit input", "enter"),
        ("tui.input.tab", "Tab / autocomplete", "tab"),
        ("tui.input.copy", "Copy selection", "ctrl+c"),
        ("tui.select.up", "Move selection up", "up"),
        ("tui.select.down", "Move selection down", "down"),
        ("tui.select.pageUp", "Selection page up", "pageUp"),
        ("tui.select.pageDown", "Selection page down", "pageDown"),
        ("tui.select.confirm", "Confirm selection", "enter"),
        ("tui.select.cancel", "Cancel selection", "escape", "ctrl+c"),
        (
            "tui.altScreen.pageUp",
            "Scroll viewport up one page",
            "pageUp"
        ),
        (
            "tui.altScreen.pageDown",
            "Scroll viewport down one page",
            "pageDown"
        ),
        ("tui.altScreen.halfPageUp", "Scroll viewport up half a page"),
        (
            "tui.altScreen.halfPageDown",
            "Scroll viewport down half a page"
        ),
        ("tui.altScreen.lineUp", "Scroll viewport up one line"),
        ("tui.altScreen.lineDown", "Scroll viewport down one line"),
        (
            "tui.altScreen.previousPrompt",
            "Jump to previous semantic prompt",
            "ctrl+shift+up",
            "ctrl+up"
        ),
        (
            "tui.altScreen.nextPrompt",
            "Jump to next semantic prompt",
            "ctrl+shift+down",
            "ctrl+down"
        ),
        (
            "tui.altScreen.search",
            "Search the primary scroll view",
            "ctrl+shift+f"
        ),
        (
            "tui.altScreen.searchNext",
            "Select the next search match",
            "enter",
            "ctrl+g"
        ),
        (
            "tui.altScreen.searchPrevious",
            "Select the previous search match",
            "shift+enter",
            "ctrl+shift+g"
        ),
        (
            "tui.altScreen.searchClose",
            "Close transcript search",
            "escape"
        ),
        ("tui.altScreen.top", "Scroll viewport to top", "ctrl+home"),
        (
            "tui.altScreen.bottom",
            "Scroll viewport to bottom",
            "ctrl+end"
        ),
        // Tree-view actions (reference app.tree.*), consumed by tree_list::TreeList::handle_key.
        (
            "app.tree.foldOrUp",
            "Fold tree branch or move up",
            if cfg!(target_os = "macos") {
                "alt+left"
            } else {
                "ctrl+left"
            },
            if cfg!(target_os = "macos") {
                "ctrl+left"
            } else {
                "alt+left"
            }
        ),
        (
            "app.tree.unfoldOrDown",
            "Unfold tree branch or move down",
            if cfg!(target_os = "macos") {
                "alt+right"
            } else {
                "ctrl+right"
            },
            if cfg!(target_os = "macos") {
                "ctrl+right"
            } else {
                "alt+right"
            }
        ),
        (
            "app.tree.editLabel",
            "Label the selected tree entry",
            "shift+l"
        ),
        (
            "app.tree.filter.default",
            "Tree filter: default view",
            "ctrl+d"
        ),
        (
            "app.tree.filter.noTools",
            "Tree filter: hide tool results",
            "ctrl+t"
        ),
        (
            "app.tree.filter.userOnly",
            "Tree filter: user messages only",
            "ctrl+u"
        ),
        (
            "app.tree.filter.labeledOnly",
            "Tree filter: labeled entries only",
            "ctrl+l"
        ),
        (
            "app.tree.filter.all",
            "Tree filter: show all entries",
            "ctrl+a"
        ),
        (
            "app.tree.filter.cycleForward",
            "Tree filter: cycle forward",
            "ctrl+o"
        ),
        (
            "app.tree.filter.cycleBackward",
            "Tree filter: cycle backward",
            "shift+ctrl+o"
        ),
    )
}

/// Formats a key id for display, as the reference's `formatKeyText` does.
/// Each `/` alternative and each `+` part is formatted alike. `alt` shows as `option` on macOS, and
/// `capitalize` raises the first letter of each part.
pub fn format_key_text(key: &str, capitalize: bool) -> String {
    key.split('/')
        .map(|alternative| {
            alternative
                .split('+')
                .map(|part| format_key_part(part, capitalize))
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// A key id as the reference's `keyText` shows it: no capitals.
pub fn key_text(key: &str) -> String {
    format_key_text(key, false)
}

fn format_key_part(part: &str, capitalize: bool) -> String {
    let name = if cfg!(target_os = "macos") && part.eq_ignore_ascii_case("alt") {
        "option"
    } else {
        part
    };
    if !capitalize {
        return name.to_owned();
    }
    let mut chars = name.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect::<String>())
        .unwrap_or_default()
}

/// Resolves user key overrides on top of definitions.
///
/// A user value replaces the defaults for that action; unknown action ids are
/// ignored. Sharing one key between actions is allowed and evicts neither binding.
#[derive(Debug, Clone)]
pub struct KeybindingsManager {
    definitions: Vec<(String, KeybindingDefinition)>,
    user_bindings: KeybindingsConfig,
    keys_by_id: HashMap<String, Vec<KeyId>>,
}

impl KeybindingsManager {
    /// Builds a manager over `definitions` with `user_bindings` overrides.
    pub fn new(
        definitions: Vec<(String, KeybindingDefinition)>,
        user_bindings: KeybindingsConfig,
    ) -> Self {
        let mut manager = Self {
            definitions,
            user_bindings,
            keys_by_id: HashMap::new(),
        };
        manager.rebuild();
        manager
    }

    /// Rebuilds the resolved table from the current overrides.
    fn rebuild(&mut self) {
        self.keys_by_id.clear();

        for (id, definition) in &self.definitions {
            let user_keys = self
                .user_bindings
                .iter()
                .find(|(overridden, _)| overridden == id)
                .map(|(_, keys)| keys.clone());
            let keys = match user_keys {
                Some(keys) => normalize_keys(&keys),
                None => normalize_keys(&definition.default_keys),
            };
            self.keys_by_id.insert(id.clone(), keys);
        }
    }

    /// Returns true when raw bytes match any key bound to `keybinding`.
    pub fn matches(&self, data: &str, keybinding: &str) -> bool {
        let keys = match self.keys_by_id.get(keybinding) {
            Some(keys) => keys,
            None => return false,
        };
        keys.iter().any(|key| matches_key(data, key))
    }

    /// Returns the resolved keys for `keybinding`, or an empty list when unknown.
    pub fn get_keys(&self, keybinding: &str) -> Vec<KeyId> {
        self.keys_by_id.get(keybinding).cloned().unwrap_or_default()
    }
}

thread_local! {
    static SHARED_KEYBINDINGS: RefCell<Rc<KeybindingsManager>> =
        RefCell::new(Rc::new(KeybindingsManager::new(tui_keybindings(), Vec::new())));
}

/// Replaces the process-wide keybindings. Components run on the UI thread, so
/// a thread-local `Rc` is enough; the terminal unit sets this from the reader
/// thread's view of the user config.
pub fn set_keybindings(manager: Rc<KeybindingsManager>) {
    SHARED_KEYBINDINGS.with(|shared| {
        *shared.borrow_mut() = manager;
    });
}

/// Returns the process-wide keybindings, defaulting to [`tui_keybindings`].
pub fn get_keybindings() -> Rc<KeybindingsManager> {
    SHARED_KEYBINDINGS.with(|shared| shared.borrow().clone())
}
