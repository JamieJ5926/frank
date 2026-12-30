//! The chat's own key actions and their bindings: a port of pi-mono 746d995
//! `packages/coding-agent/src/core/keybindings.ts` onto `frank-tui`'s manager. Each action is a
//! module under `keymap/` that holds its id, description and default keys; `keymap/entries.rs`
//! lists them. `assets/config/keybindings.toml` lists the same defaults, one row per action, and
//! `<agent dir>/keybindings.toml` overrides them one id at a time. The resolved table is installed
//! as the process-wide keybindings, so the tree view answers to the same file.

use std::io;
use std::path::Path;
use std::rc::Rc;

use anyhow::{Context, Result};
use frank_tui::keybindings::{
    KeybindingDefinition, KeybindingsConfig, KeybindingsManager, set_keybindings, tui_keybindings,
};
use frank_tui::keys::KeyId;

use crate::keys::canonical_key_id;

mod agent_cancel;
mod agents_chat_split_toggle;
mod approval_approve;
mod approval_deny;
mod child_back;
mod child_list;
mod child_next;
mod child_prev;
mod copy_selection;
mod cursor_left;
mod cursor_line_end;
mod cursor_line_start;
mod cursor_right;
mod cursor_word_left;
mod cursor_word_right;
mod cycle_model_backward;
mod cycle_model_forward;
mod cycle_thinking;
mod delete_char_forward;
mod delete_to_line_end;
mod delete_to_line_start;
mod delete_word_backward;
mod delete_word_forward;
mod dequeue;
mod editor;
mod entries;
mod expand;
mod expand_paste;
mod follow_up;
mod history_next;
mod history_previous;
mod history_search;
mod home;
mod hud_narrow;
mod hud_place;
mod hud_widen;
mod input_focus;
mod interrupt;
mod newline;
mod panel_arrows;
mod panel_focus;
mod panel_focus_prev_tab;
mod panel_next_row;
mod panel_next_tab;
mod panel_prev_row;
mod panel_prev_tab;
mod panel_refresh;
mod panel_settled_toggle;
mod panel_toggle;
mod panel_tree_toggle;
mod panel_wide_toggle;
mod promote;
mod quit;
mod recent_chats;
mod scroll_bottom;
mod scroll_page_down;
mod scroll_page_up;
mod scroll_top;
mod send;
mod session_delete;
mod session_rename;
mod sessions;
mod session_new_tab;
mod session_toggle_preview;
mod session_toggle_sort;
mod settings_next_tab;
mod settings_prev_tab;
mod sidechat_focus;
mod sidechat_log;
mod steer;
mod tab_1;
mod tab_2;
mod tab_3;
mod tab_4;
mod tab_5;
mod tab_6;
mod tab_7;
mod tab_8;
mod tab_9;
mod tab_next;
mod tab_prev;
mod theme_toggle;
mod pick_save_default;
mod thinking_expand;
mod toggle_thinking;
mod tools_expand_bodies;
mod undo;
mod yank;
mod yank_pop;

use entries::{ActionSpec, ENTRIES};

pub const FILE: &str = "keybindings.toml";

/// A chat key action. The declaration order is `ALL`'s order and `entries::ENTRIES`'s order, and
/// indexes `ChatKeys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Send,
    Newline,
    FollowUp,
    Steer,
    Promote,
    Dequeue,
    Interrupt,
    Expand,
    ExpandPaste,
    CycleThinking,
    CycleModelForward,
    CycleModelBackward,
    ToggleThinking,
    ThinkingExpand,
    ToolsExpandBodies,
    Quit,
    ScrollPageUp,
    ScrollPageDown,
    ScrollTop,
    ScrollBottom,
    PanelToggle,
    PanelWideToggle,
    HudPlace,
    HudWiden,
    HudNarrow,
    ThemeToggle,
    PickSaveDefault,
    PanelArrows,
    PanelFocus,
    PanelFocusPrevTab,
    InputFocus,
    PanelNextTab,
    PanelPrevTab,
    SettingsNextTab,
    SettingsPrevTab,
    PanelNextRow,
    PanelPrevRow,
    PanelRefresh,
    SessionToggleSort,
    SessionRename,
    SessionDelete,
    SessionTogglePreview,
    SessionNewTab,
    CursorWordLeft,
    CursorWordRight,
    DeleteWordBackward,
    DeleteWordForward,
    PanelTreeToggle,
    PanelSettledToggle,
    AgentsChatSplitToggle,
    ApprovalApprove,
    ApprovalDeny,
    HistoryPrevious,
    HistoryNext,
    CopySelection,
    CursorLeft,
    CursorRight,
    CursorLineStart,
    CursorLineEnd,
    DeleteCharForward,
    DeleteToLineStart,
    DeleteToLineEnd,
    Yank,
    YankPop,
    Undo,
    AgentCancel,
    HistorySearch,
    Home,
    /// Opens the session picker.
    Sessions,
    /// Opens the popup of recent chats.
    RecentChats,
    ChildList,
    ChildNext,
    ChildPrev,
    ChildBack,
    Tab1,
    Tab2,
    Tab3,
    Tab4,
    Tab5,
    Tab6,
    Tab7,
    Tab8,
    Tab9,
    TabPrev,
    TabNext,
    SidechatFocus,
    SidechatLog,
    Editor,
}

impl Action {
    pub const COUNT: usize = 88;
    pub const ALL: [Action; Self::COUNT] = [
        Action::Send,
        Action::Newline,
        Action::FollowUp,
        Action::Steer,
        Action::Promote,
        Action::Dequeue,
        Action::Interrupt,
        Action::Expand,
        Action::ExpandPaste,
        Action::CycleThinking,
        Action::CycleModelForward,
        Action::CycleModelBackward,
        Action::ToggleThinking,
        Action::ThinkingExpand,
        Action::ToolsExpandBodies,
        Action::Quit,
        Action::ScrollPageUp,
        Action::ScrollPageDown,
        Action::ScrollTop,
        Action::ScrollBottom,
        Action::PanelToggle,
        Action::PanelWideToggle,
        Action::HudPlace,
        Action::HudWiden,
        Action::HudNarrow,
        Action::ThemeToggle,
        Action::PickSaveDefault,
        Action::PanelArrows,
        Action::PanelFocus,
        Action::PanelFocusPrevTab,
        Action::InputFocus,
        Action::PanelNextTab,
        Action::PanelPrevTab,
        Action::SettingsNextTab,
        Action::SettingsPrevTab,
        Action::PanelNextRow,
        Action::PanelPrevRow,
        Action::PanelRefresh,
        Action::SessionToggleSort,
        Action::SessionRename,
        Action::SessionDelete,
        Action::SessionTogglePreview,
        Action::SessionNewTab,
        Action::CursorWordLeft,
        Action::CursorWordRight,
        Action::DeleteWordBackward,
        Action::DeleteWordForward,
        Action::PanelTreeToggle,
        Action::PanelSettledToggle,
        Action::AgentsChatSplitToggle,
        Action::ApprovalApprove,
        Action::ApprovalDeny,
        Action::HistoryPrevious,
        Action::HistoryNext,
        Action::CopySelection,
        Action::CursorLeft,
        Action::CursorRight,
        Action::CursorLineStart,
        Action::CursorLineEnd,
        Action::DeleteCharForward,
        Action::DeleteToLineStart,
        Action::DeleteToLineEnd,
        Action::Yank,
        Action::YankPop,
        Action::Undo,
        Action::AgentCancel,
        Action::HistorySearch,
        Action::Home,
        Action::Sessions,
        Action::RecentChats,
        Action::ChildList,
        Action::ChildNext,
        Action::ChildPrev,
        Action::ChildBack,
        Action::Tab1,
        Action::Tab2,
        Action::Tab3,
        Action::Tab4,
        Action::Tab5,
        Action::Tab6,
        Action::Tab7,
        Action::Tab8,
        Action::Tab9,
        Action::TabPrev,
        Action::TabNext,
        Action::SidechatFocus,
        Action::SidechatLog,
        Action::Editor,
    ];

    fn spec(self) -> &'static ActionSpec {
        ENTRIES[self as usize]
    }

    pub fn id(self) -> &'static str {
        self.spec().id
    }

    pub fn description(self) -> &'static str {
        self.spec().description
    }
}

/// The resolved keys of every chat action, indexed by `Action as usize`.
#[derive(Clone)]
pub struct ChatKeys {
    keys: [Vec<KeyId>; Action::COUNT],
}

impl ChatKeys {
    pub fn default_keys(action: Action) -> Vec<KeyId> {
        action
            .spec()
            .default_keys
            .iter()
            .map(|key| (*key).to_owned())
            .collect()
    }

    pub fn definitions() -> Vec<(String, KeybindingDefinition)> {
        Action::ALL
            .iter()
            .map(|&action| {
                (
                    action.id().to_owned(),
                    KeybindingDefinition {
                        default_keys: Self::default_keys(action),
                        description: action.description(),
                    },
                )
            })
            .collect()
    }

    /// Resolves the chat keys over the defaults and `<agent_dir>/keybindings.toml`, and installs the
    /// same bindings as the process-wide keybindings.
    pub fn resolve(agent_dir: &Path) -> Result<(Self, Vec<String>)> {
        let mut definitions = tui_keybindings();
        // The word actions are also tui.editor ids that tui_keybindings() defines; the chat row replaces that definition.
        for (id, definition) in Self::definitions() {
            match definitions.iter_mut().find(|(known, _)| *known == id) {
                Some(existing) => existing.1 = definition,
                None => definitions.push((id, definition)),
            }
        }
        let (overrides, warnings) = read_overrides(&agent_dir.join(FILE), &definitions)?;
        let manager = KeybindingsManager::new(definitions, overrides);
        let keys = std::array::from_fn(|index| {
            let action = Action::ALL[index];
            let mut keys = manager.get_keys(action.id());
            if let Some(settle) = action.spec().settle {
                settle(&mut keys);
            }
            keys
        });
        set_keybindings(Rc::new(manager));
        Ok((Self { keys }, warnings))
    }

    pub fn matches(&self, action: Action, id: Option<&str>) -> bool {
        id.is_some_and(|id| {
            self.keys[action as usize]
                .iter()
                .any(|key| key.as_str() == id)
        })
    }

    /// `true` when `text` is one of `action`'s keys ignoring case, so a shifted letter answers the
    /// action bound to the lower-case one.
    pub fn matches_ignoring_case(&self, action: Action, text: Option<&str>) -> bool {
        text.is_some_and(|text| {
            self.keys[action as usize]
                .iter()
                .any(|key| key.eq_ignore_ascii_case(text))
        })
    }

    pub fn label(&self, action: Action) -> String {
        self.keys[action as usize]
            .first()
            .map(|key| frank_tui::key_text(key))
            .unwrap_or_default()
    }

    /// Two key labels as one pair. The second drops the prefix the first shares, so `alt+j` and `alt+k` read `alt+j/k`.
    pub fn pair(first: &str, second: &str) -> String {
        let shared = &first[..first.rfind('+').map_or(0, |at| at + 1)];
        format!("{first}/{}", second.strip_prefix(shared).unwrap_or(second))
    }

    /// The resolved keys of `action`, in their resolved order.
    pub fn keys(&self, action: Action) -> &[KeyId] {
        &self.keys[action as usize]
    }

    /// The idle hint row: each template in `hints` with its `{action id}` placeholders replaced by
    /// that action's resolved key label, the rows that survive joined by `separator`. A template
    /// naming an unbound or unknown action is left out, so a rebound key shows its real binding
    /// and an unbound one shows nothing. `None` when no template survives.
    pub fn hint_row(&self, hints: &[String], separator: &str) -> Option<String> {
        let rows: Vec<String> = hints
            .iter()
            .filter_map(|template| self.fill_hint(template))
            .collect();
        (!rows.is_empty()).then(|| rows.join(separator))
    }

    fn fill_hint(&self, template: &str) -> Option<String> {
        let mut out = String::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let (before, after) = rest.split_at(open);
            out.push_str(before);
            let close = after.find('}')?;
            let id = &after[1..close];
            let action = Action::ALL.iter().find(|action| action.id() == id)?;
            let label = self.label(*action);
            if label.is_empty() {
                return None;
            }
            out.push_str(&label);
            rest = &after[close + 1..];
        }
        out.push_str(rest);
        Some(out)
    }
}

/// The overrides in `path` that apply, and one warning per entry dropped. A missing file has no
/// overrides. An id no binding defines, or a value that is not a list of valid key ids, is dropped.
fn read_overrides(
    path: &Path,
    known: &[(String, KeybindingDefinition)],
) -> Result<(KeybindingsConfig, Vec<String>)> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut overrides = Vec::new();
    let mut warnings = Vec::new();
    for (id, value) in table {
        if !known.iter().any(|(known_id, _)| *known_id == id) {
            warnings.push(format!(
                "warning: {}: {id} is not a keybinding; ignored",
                path.display()
            ));
            continue;
        }
        let Some(keys) = key_list(&value) else {
            warnings.push(format!(
                "warning: {}: {id} = {value} is not a list of key ids; ignored",
                path.display()
            ));
            continue;
        };
        let canonical: Vec<Option<KeyId>> = keys.iter().map(|key| canonical_key_id(key)).collect();
        match canonical.iter().position(Option::is_none) {
            None => overrides.push((id, canonical.into_iter().flatten().collect())),
            Some(index) => warnings.push(format!(
                "warning: {}: {id} = {value} names {:?}, which is not a key id; ignored",
                path.display(),
                keys[index]
            )),
        }
    }
    Ok((overrides, warnings))
}

fn key_list(value: &toml::Value) -> Option<Vec<KeyId>> {
    value
        .as_array()?
        .iter()
        .map(|key| key.as_str().map(str::to_owned))
        .collect()
}
