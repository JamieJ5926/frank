//! `/tree`: the session tree as a browser over the chat body. The leaf is never written, so a
//! reopened session starts on the last entry in file order. A move that leaves messages behind
//! offers the three branch-summary choices pi's `/tree` offers (interactive-mode.ts:5600-5700@746d995).

use std::path::Path;

use frank_session::session::SessionEntry;
use frank_types::ImageContent;

use super::child_nav;
use super::remote::RemoteChat as Chat;
use frank_tui::{FilterMode, TreeEntry, TreeEntryKind, TreeList};
use frank_tui_chat::chat::SelectItem;

use super::cmd_session;
use super::look_map;
use super::state::{ChatState, Pick, PickRow, TreeMove};
use super::tree_rows;

/// The `/tree` choice values: move without a summary, summarise, or summarise with a typed prompt.
pub(super) const CHOOSE_NONE: &str = "none";
pub(super) const CHOOSE_SUMMARIZE: &str = "summarize";
pub(super) const CHOOSE_CUSTOM: &str = "custom";

/// The prefix a row for another session carries. A row names a session, not an entry of this one,
/// so Enter on it reports the session instead of moving the leaf.
const SESSION_ROW_PREFIX: &str = "session:";

/// `/tree`. Opens the browser with the cursor on the current leaf, above it the session it was
/// forked from, below it the sessions forked from this one.
pub fn open(chat: &Chat, state: &mut ChatState) {
    open_at(chat, state, None);
}

/// `/tree` with the cursor on `focus` when the browser holds that row, which is how a label edit
/// comes back to the tree it started from.
pub fn open_at(chat: &Chat, state: &mut ChatState, focus: Option<&str>) {
    // The browser leaves any `/tree` prompt, and the draft it set aside comes back here.
    state.tree_move = None;
    state.input.unpark();
    let entries = chat.tree();
    let leaf = tree_rows::visible_leaf(&entries, chat.leaf_id().as_deref());
    let list = TreeList::new(
        family_rows(chat, entries),
        leaf.clone(),
        focus.or(leaf.as_deref()),
        FilterMode::Default,
        look_map::tree_style(state.texts()),
    );
    state.open_tree(list);
}

/// The browser's row for the entries the daemon did not send above its first one. Enter on it
/// does nothing.
const EARLIER_ROW: &str = "notice:earlier";

/// The rows of the browser: the notice for the entries not loaded, the parent session's row, then
/// this session's entries in file order, then a row per session forked from it.
fn family_rows(chat: &Chat, entries: Vec<SessionEntry>) -> Vec<TreeEntry> {
    let id = chat.session_id().unwrap_or_default();
    let mut rows = Vec::new();
    let earlier = chat.earlier_entries();
    if earlier > 0 {
        rows.push(TreeEntry {
            id: EARLIER_ROW.to_owned(),
            parent_id: None,
            timestamp: String::new(),
            kind: TreeEntryKind::Other(tree_rows::earlier_notice(earlier)),
            text: String::new(),
            label: None,
        });
    }
    if let Some(parent) = chat.session_parent() {
        rows.push(session_row("parent", &parent));
    }
    let labels = frank_session::session::entries::labels(&entries);
    rows.extend(tree_rows::rows(entries, &labels));
    for child in child_sessions(chat, &id) {
        rows.push(session_row("fork", &child));
    }
    rows
}

/// A row for another session: `[parent <id>]` or `[fork <id>]`.
fn session_row(role: &str, id: &str) -> TreeEntry {
    TreeEntry {
        id: format!("{SESSION_ROW_PREFIX}{id}"),
        parent_id: None,
        timestamp: String::new(),
        kind: TreeEntryKind::Other(format!("{role} {id}")),
        text: id.to_owned(),
        label: None,
    }
}

/// The ids of the sessions in this session's directory whose header names `id` as their parent.
fn child_sessions(chat: &Chat, id: &str) -> Vec<String> {
    let Some(dir) = chat
        .session_file()
        .and_then(|path| path.parent().map(Path::to_path_buf))
    else {
        return Vec::new();
    };
    child_nav::headers(&dir)
        .into_iter()
        .filter(|(_, header)| header.parent_session.as_deref() == Some(id))
        .map(|(_, header)| header.id.clone())
        .collect()
}

/// Whether the browser's row `id` is the notice for the entries not loaded, which moves nowhere and
/// asks the daemon for nothing.
pub(super) fn is_earlier_row(id: &str) -> bool {
    id == EARLIER_ROW
}

/// Whether the browser's row `id` names another session rather than an entry of this one.
pub(super) fn is_session_row(id: &str) -> bool {
    id.starts_with(SESSION_ROW_PREFIX)
}

/// Enter on the browser's row `id`, moving without a summary. The current leaf is `Already at this
/// point`; a row for another session names it; any other entry moves the leaf there.
pub async fn navigate(chat: &Chat, state: &mut ChatState, id: &str) {
    if let Some(other) = id.strip_prefix(SESSION_ROW_PREFIX) {
        let notice = format!("session {other} is another session: /resume opens it");
        state.push_notice(notice);
        return;
    }
    let shown = tree_rows::visible_leaf(&chat.tree(), chat.leaf_id().as_deref());
    if shown.as_deref() == Some(id) {
        let notice = state.texts().tree_already_at_point.clone();
        state.push_notice(notice);
        return;
    }
    let images = cmd_session::picked_images(chat, id);
    match chat.navigate(id).await {
        Ok(navigated) => landed(chat, state, navigated.editor_text, images),
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// Shows the branch a move landed on: the transcript, and a user message's text and pictures in
/// the input box when the input was empty. Warnings the move raised follow the redraw.
pub(super) fn landed(
    chat: &Chat,
    state: &mut ChatState,
    editor_text: Option<String>,
    images: Option<Vec<ImageContent>>,
) {
    state.reset();
    let input_empty = state.input.lines().iter().all(String::is_empty);
    cmd_session::draw_branch(chat, state);
    if let (true, Some(text)) = (input_empty, editor_text) {
        cmd_session::put_back_or_warn(state, &text, images);
    }
    let notice = state.texts().tree_navigated_notice.clone();
    state.push_row_notice(notice);
    for warning in chat.take_warnings() {
        state.push_warning(warning);
    }
}

/// Opens the three choices for a move to `id` that leaves messages behind. The highlighted row is
/// `No summary`.
pub fn open_choices(state: &mut ChatState, id: &str, max_visible: usize) {
    let texts = state.texts();
    let rows: Vec<PickRow> = [
        (CHOOSE_NONE, &texts.tree_summary_no),
        (CHOOSE_SUMMARIZE, &texts.tree_summarize),
        (CHOOSE_CUSTOM, &texts.tree_summarize_custom),
    ]
    .into_iter()
    .map(|(value, label)| PickRow {
        item: SelectItem {
            hint: None,
            directory: false,
            value: value.to_owned(),
            label: label.to_owned(),
            description: None,
        },
        search: label.to_owned(),
        default: false,
        current: false,
    })
    .collect();
    let ask = state.texts().tree_summary_ask.clone();
    state.push_notice(ask);
    state.tree_move = Some(TreeMove::Choose(id.to_owned()));
    state.open_pick(
        Pick::BranchSummary,
        rows,
        String::new(),
        CHOOSE_NONE.to_owned(),
        max_visible,
    );
}

/// Asks for the custom summary prompt: the input box takes the instructions. Enter summarises the
/// branch; Esc or a blank line goes back to the choices.
pub(super) fn open_custom(state: &mut ChatState, id: &str) {
    state.tree_move = Some(TreeMove::Custom(id.to_owned()));
    let hint = state.texts().tree_summary_custom_hint.clone();
    state.push_notice(hint);
}

/// Shift+L in the browser: the input box takes the label for row `id`, prefilled with the label it
/// already carries. Enter writes it, a blank line clears it, and Esc leaves the tree unchanged.
pub fn open_label(state: &mut ChatState, id: &str, label: Option<&str>) {
    state.tree_move = Some(TreeMove::Label(id.to_owned()));
    // The label borrows the input until `open_at`, so the draft waits aside.
    state.input.park();
    state.set_input_text(label.unwrap_or_default());
    let hint = state.texts().tree_label_hint.clone();
    state.push_notice(hint);
}

/// Esc in the custom prompt: back to the choices, which replace the typed text.
pub(super) fn back_to_choices(state: &mut ChatState, max_visible: usize) {
    if let Some(TreeMove::Custom(id)) = state.tree_move.take() {
        open_choices(state, &id, max_visible);
    }
}
