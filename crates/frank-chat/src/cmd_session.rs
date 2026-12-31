//! The `/new`, `/resume`, `/clone`, `/fork` and `/export` commands, and the session picker `/resume`
//! opens and the message picker `/fork` opens. Ported from pi-mono at 746d995: the `/new` handler and
//! `handleResumeSession` (interactive-mode.ts), and the session selector's row text and date ages
//! (session-selector.ts, `formatSessionDate`).

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::cmd_session_headers::with_project_headers;
use super::commands::entries::Command;
use super::remote::{
    CloneOutcome, RemoteChat as Chat, SessionPreviewReply, SessionSearchReply, SwitchJob, Switched,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use frank_session::session::{SessionEntry, SessionListing, SessionManager};
use frank_rpc::protocol::MirrorParts;
use frank_types::{ImageContent, Message, UserContent, UserMessageContent};
use frank_tui_chat::chat::SelectItem;
use frank_panel_wire::SessionPhase;
use tokio::task::{JoinError, JoinHandle};

use super::state::composer;
use super::state::{
    BodyMatch, ChatState, Pick, PickRow, RenameDraft, SessionScope, SessionSort, preview_key,
};

/// The mirror parts `command` reads, or `None` when it reads no branch view. `/tree`,
/// `/cost`, `/usage` and `/compact` read the entries (`tree`); `/context`,
/// `/plan review` and `/copy` read the branch's messages (`branch`); the fork picker reads
/// `fork`, and `tree` for the picked message's pictures; `/session` counts from the entries and shows the branch (`tree` and `branch`).
fn branch_view_parts(command: Command) -> Option<MirrorParts> {
    let tree = MirrorParts {
        tree: true,
        ..MirrorParts::BASE
    };
    let branch = MirrorParts {
        branch: true,
        ..MirrorParts::BASE
    };
    match command {
        Command::Tree | Command::Compact | Command::Cost | Command::Usage => Some(tree),
        Command::Context | Command::Copy | Command::PlanReview => Some(branch),
        Command::Fork => Some(MirrorParts {
            fork: true,
            tree: true,
            ..MirrorParts::BASE
        }),
        Command::Session => Some(MirrorParts {
            tree: true,
            branch: true,
            ..MirrorParts::BASE
        }),
        _ => None,
    }
}

/// Asks for the branch view `command` reads and refreshes the mirror so the command reads it. The
/// chat and `frank session cmd` both run this before a command reads the tree or the branch, so a
/// command never reads a mirror that lacks what it needs.
pub(crate) async fn load_branch_view(chat: &Chat, command: Command) -> Result<()> {
    let Some(parts) = branch_view_parts(command) else {
        return Ok(());
    };
    chat.want_parts(parts);
    chat.refresh().await
}

/// `/resume`. Opens the picker of this project's sessions, newest first, with the top row
/// highlighted. Every open starts from this project and the last-modified order.
pub async fn resume(chat: &Chat, state: &mut ChatState, max_visible: usize) {
    state.session_scope = SessionScope::default();
    state.session_sort = SessionSort::default();
    state.session_pick.open();
    let rows = match picker_rows(chat, state).await {
        Ok(rows) => rows,
        Err(error) => {
            // No picker opens, so the draft a key set aside for it goes back.
            state.close_pick();
            state.push_notice(unlisted(&error));
            return;
        }
    };
    state.open_pick(
        Pick::Session,
        rows,
        String::new(),
        String::new(),
        max_visible,
    );
}

/// Switches the open `/resume` picker between this project's sessions and every project's.
pub async fn toggle_scope(chat: &Chat, state: &mut ChatState, max_visible: usize) {
    let scope = state.session_scope;
    state.session_scope = match state.session_scope {
        SessionScope::Current => SessionScope::All,
        SessionScope::All => SessionScope::Current,
    };
    // The body answer was for the other scope; the search re-sent after this lands its own.
    state.session_pick.body = None;
    let rows = match picker_rows(chat, state).await {
        Ok(rows) => rows,
        Err(error) => {
            state.session_scope = scope;
            return hint_unlisted(state, &error);
        }
    };
    state.replace_pick_rows(rows, max_visible);
    let notice = match state.session_scope {
        SessionScope::Current => state.texts().session_scope_current.clone(),
        SessionScope::All => state.texts().session_scope_all.clone(),
    };
    state.push_notice(notice);
}

/// Switches the open `/resume` picker between last-modified and created order.
pub async fn toggle_sort(chat: &Chat, state: &mut ChatState, max_visible: usize) {
    let sort = state.session_sort;
    state.session_sort = match state.session_sort {
        SessionSort::Modified => SessionSort::Created,
        SessionSort::Created => SessionSort::Modified,
    };
    let rows = match picker_rows(chat, state).await {
        Ok(rows) => rows,
        Err(error) => {
            state.session_sort = sort;
            return hint_unlisted(state, &error);
        }
    };
    state.replace_pick_rows(rows, max_visible);
    let notice = match state.session_sort {
        SessionSort::Modified => state.texts().session_sort_modified.clone(),
        SessionSort::Created => state.texts().session_sort_created.clone(),
    };
    state.push_notice(notice);
}

/// The earliest message timestamp on the chat's active session branch, when the chat's daemon and
/// session file are on this machine. A peer machine's session path is never read as local. An
/// uncompacted branch whose whole history is loaded already starts at its first message, so its
/// file need not be opened.
pub(crate) fn local_message_floor(chat: &Chat) -> Option<i64> {
    if chat.peer_name().is_some() {
        return None;
    }
    let compacted = chat
        .control_entries()
        .iter()
        .any(|entry| matches!(entry, SessionEntry::Compaction(_)));
    if !compacted && chat.earlier_messages() == 0 {
        return None;
    }
    // The daemon already has the session loaded, so its mirror carries the floor: reading the
    // whole session file here parses every entry again and delays the first paint of a long chat.
    if let Some(floor) = chat.branch_floor_ms() {
        return Some(floor);
    }
    let path = chat.session_file()?;
    SessionManager::open_read_only(&path).ok()?.branch_message_floor_ms()
}

/// Draws the branch the chat has open into the transcript: the rosters its tool results carry, then
/// the history itself. Every path that opens an existing session ends here, so a startup that
/// opens one (`-c`, `--session`, `--fork`, `/restart`) and `/resume`, `/clone` and `/fork` all draw
/// the same branch. A new session has no history, so this leaves it empty.
pub fn draw_branch(chat: &Chat, state: &mut ChatState) {
    state.clear_measured_context();
    state.seed_rosters(&chat.roster_messages(), chat.session_file().as_deref());
    let entries = chat.control_entries();
    state.note_compactions(&entries);
    state.replace_history_with_floor(
        &chat.history(),
        chat.last_call().as_ref(),
        chat.earlier_messages(),
        local_message_floor(chat),
        chat.history_round(),
    );
    state.set_orchestrated(frank_runtime::runtime::orchestrate_flag(&entries).unwrap_or(false));
    // The queue the attach snapshot carried, taken once; an empty queue clears the rows the chat
    // drew from an earlier attach, so only a queue an attach set is adopted.
    if let Some((steers, follow_ups)) = chat.take_queued() {
        state.adopt_queue(steers, follow_ups);
    }
}

/// `/new`, first half. Draws the row that stands for the wait while the daemon opens the session.
pub fn new_starting(state: &mut ChatState) {
    let starting = state.texts().session_new_starting.clone();
    state.push_notice(starting);
}

/// `/new`, second half. Starts an empty session; the transcript clears on success, dropping the starting row.
pub fn new_finished(chat: &Chat, state: &mut ChatState, result: anyhow::Result<()>) {
    match result {
        Ok(()) => {
            // A draft parked under a tree prompt comes back to the box, so the new session keeps it.
            state.input.unpark();
            // Rows a refused dequeue left queued belong in the new draft, not dropped.
            state.restore_queued_to_input();
            state.reset();
            let status = state.texts().session_new_status.clone();
            state.push_notice(status);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
    push_warnings(chat, state);
}

/// `/session delete`. Removes this session's file and sidecars, then starts an empty session in
/// the same directory, and notes what went. It refuses while a reply runs: the run writes the file.
pub async fn delete(chat: &Chat, state: &mut ChatState) {
    match chat.delete_session().await {
        Ok(removed) => {
            state.reset();
            let names: Vec<String> = removed
                .iter()
                .filter_map(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect();
            let notice = format!(
                "session delete: removed {} file(s) [{}]; an empty session is open",
                names.len(),
                names.join(", ")
            );
            state.push_row_notice(notice);
        }
        Err(error) => state.push_error(format!("session delete: {error:#}")),
    }
    push_warnings(chat, state);
}

/// Starts the pick of the session `session` names, which the picker's Enter makes. The daemon's
/// switch and its mirror run on a task, so the chat keeps drawing and reading keys until the reply
/// lands; the caller hands that task's answer to [`finish_choose`].
pub fn choose(chat: &Chat, state: &mut ChatState, session: &str) -> Option<SwitchJob> {
    let pick = &mut state.session_pick;
    let started = chat.begin_switch(session, &mut pick.search_job, &mut pick.preview_job);
    // A search the switch took answers nothing, so the next one is free to start.
    if pick.search_job.is_none() {
        pick.search_in_flight = false;
        pick.pending_query = None;
    }
    match started {
        Ok(job) => Some(job),
        Err(error) => {
            state.push_error(format!("{error:#}"));
            push_warnings(chat, state);
            None
        }
    }
}

/// Draws the session a started pick answered with, or joins the session the daemon already runs
/// under the file's name.
pub async fn finish_choose(chat: &Chat, state: &mut ChatState, switched: Result<Switched>) -> bool {
    match switched {
        Ok(switched) => {
            // A rejoin the pick made is drawn after the transcript resets below, so the user sees its notice.
            let mut rejoined = None;
            let left = chat.session_id();
            match chat.finish_switch(switched) {
                Ok(Some(session)) => {
                    let reattached = chat.reattach_rejoining(&session).await;
                    rejoined = chat.take_rejoined();
                    if let Err(error) = reattached {
                        if let Some(rejoin) = &rejoined {
                            state.draw_rejoin(rejoin, &chat.history());
                        }
                        state.push_error(format!("{error:#}"));
                        push_warnings(chat, state);
                        return false;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    state.push_error(format!("{error:#}"));
                    push_warnings(chat, state);
                    return false;
                }
            }
            state.reset();
            // The draft was typed in the session left, so it does not follow. A pick of the session
            // already shown keeps it.
            if chat.session_id() != left {
                state.stash_draft();
            }
            draw_branch(chat, state);
            if let Some(rejoin) = &rejoined {
                state.draw_rejoin(rejoin, &chat.history());
            }
            let status = state.texts().session_resumed_status.clone();
            state.push_row_notice(status);
            push_open_notices(chat, state);
            push_warnings(chat, state);
            true
        }
        Err(error) => {
            state.push_error(format!("{error:#}"));
            push_warnings(chat, state);
            false
        }
    }
}

/// `/clone`. Copies the active branch into a new session and draws it. With no conversation on the
/// branch it only notes that.
pub async fn clone(chat: &Chat, state: &mut ChatState) {
    if let Some(why) = chat.outside_refusal() {
        state.push_error(why.to_owned());
        return;
    }
    if !chat.has_conversation() {
        let notice = state.texts().session_clone_empty.clone();
        state.push_notice(notice);
        return;
    }
    match chat.clone_session().await {
        Ok(CloneOutcome::Switched) => {
            state.reset();
            draw_branch(chat, state);
            let status = state.texts().session_clone_status.clone();
            state.push_row_notice(status);
            push_open_notices(chat, state);
        }
        // A copy beside a running reply: the chat stays on its session and its stream stays as it is.
        Ok(CloneOutcome::Beside) => {
            let notice = state.texts().session_clone_busy.clone();
            state.push_row_notice(notice);
        }
        Ok(CloneOutcome::Nothing) => {}
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// `/fork` with no argument. Opens the picker of the user messages, the last one highlighted.
pub fn fork_picker(chat: &Chat, state: &mut ChatState, max_visible: usize) {
    let messages = chat.fork_messages();
    let Some((last, _)) = messages.last() else {
        let notice = state.texts().session_fork_empty.clone();
        state.push_notice(notice);
        return;
    };
    let current = last.clone();
    let rows = fork_rows(&messages, state.texts());
    // The picker borrows the input, so the draft waits aside.
    state.park_draft();
    state.open_pick(Pick::Fork, rows, String::new(), current, max_visible);
}

/// The pictures of the user message `id`, or `None` when the mirror's tree window does not hold
/// it. Read before a fork or a tree move, which both refresh the mirror.
pub(crate) fn picked_images(chat: &Chat, id: &str) -> Option<Vec<ImageContent>> {
    chat.tree().into_iter().find_map(|entry| {
        let SessionEntry::Message(entry) = entry else {
            return None;
        };
        if entry.id != id {
            return None;
        }
        let Message::User(user) = entry.message else {
            return Some(Vec::new());
        };
        let UserMessageContent::Blocks(blocks) = user.content else {
            return Some(Vec::new());
        };
        let images = blocks.into_iter().filter_map(|block| match block {
            UserContent::Image(image) => Some(image),
            UserContent::Text(_) => None,
        });
        Some(images.collect())
    })
}

/// Puts the saved message `text` back above the draft with its pictures, or says they are lost.
pub(crate) fn put_back_or_warn(
    state: &mut ChatState,
    text: &str,
    images: Option<Vec<ImageContent>>,
) {
    if images.is_none() && text.contains("[Image #") {
        state.push_warning("the message's pictures were not brought back".to_owned());
    }
    let message = composer::Message::from_images(text, images.unwrap_or_default());
    state.put_back(vec![message], "\n\n");
}

/// Forks before the user message the `/fork` picker chose. The message's text goes back into the
/// input box after the swap with its pictures, ahead of any draft the box already held.
pub async fn fork(chat: &Chat, state: &mut ChatState, id: &str) {
    let images = picked_images(chat, id);
    match chat.fork(id).await {
        Ok(text) => {
            state.reset();
            draw_branch(chat, state);
            if let Some(text) = text {
                put_back_or_warn(state, &text, images);
            }
            let status = state.texts().session_fork_status.clone();
            state.push_row_notice(status);
            push_open_notices(chat, state);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// `/export [path]`. Writes the session where `path` says, or at the default name when none is
/// given, and notes the path it wrote.
pub async fn export(chat: &Chat, state: &mut ChatState, rest: &str) {
    let output = (!rest.is_empty()).then(|| Path::new(rest));
    match chat.export(output).await {
        Ok(path) => {
            let status = state
                .texts()
                .session_export_status
                .replace("{path}", &path.display().to_string());
            state.push_notice(status);
        }
        Err(error) => {
            let row = state
                .texts()
                .session_export_failed
                .replace("{error}", &format!("{error:#}"));
            state.push_error(row);
        }
    }
}

/// `/dump [path]`. Writes the rendered system prompt and the tool list a run in this directory
/// sends to `path`, or to the `promptDumpName` name in the working directory, and notes where it
/// wrote. The prompt is rendered here, in the client, from the same settings files the daemon
/// reads, so the file holds what a run in this directory would send rather than a frozen copy of
/// the session's own request bytes.
pub async fn dump(chat: &Chat, state: &mut ChatState, rest: &str) {
    let text = match frank_commands::config_show::prompt_dump_text(chat.trust_override()).await {
        Ok(text) => text,
        Err(error) => {
            state.push_error(format!("dump: {error:#}"));
            return;
        }
    };
    let path = match dump_path(rest) {
        Ok(path) => path,
        Err(error) => {
            state.push_error(error);
            return;
        }
    };
    match std::fs::write(&path, text) {
        Ok(()) => state.push_notice(format!("Dumped system prompt to {}", path.display())),
        Err(error) => state.push_error(format!("dump: writing {}: {error}", path.display())),
    }
}

/// Where `/dump` writes: `rest` as given, or the `promptDumpName` file name in the working
/// directory when the command names no path.
fn dump_path(rest: &str) -> Result<std::path::PathBuf, String> {
    let rest = rest.trim();
    if !rest.is_empty() {
        return Ok(rest.into());
    }
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys).map_err(|error| format!("dump: {error:#}"))?;
    let cwd = std::env::current_dir().map_err(|error| format!("dump: {error}"))?;
    Ok(cwd.join(app.prompt_dump_name))
}

/// `/share`: seals this session's page, uploads it, and shows the link. The link carries the key as
/// its fragment, so the store never sees it.
pub async fn share(chat: &Chat, state: &mut ChatState) {
    match chat.share().await {
        Ok(link) => {
            state.push_notice(link.url);
            if let Some(store) = link.store_url {
                state.push_notice(store);
            }
            if let Some(note) = link.note {
                state.push_warning(note);
            }
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// `/name [text]`, the one name for setting the session title. With no text it shows the title
/// the session holds now; with text it stores the sanitized text and shows what was stored. pi
/// `handleNameCommand` (interactive-mode.ts:6680).
pub async fn title(chat: &Chat, state: &mut ChatState, rest: &str) {
    if rest.trim().is_empty() {
        let notice = title_notice(chat.session_name(), state.texts());
        state.push_notice(notice);
        return;
    }
    match chat.set_session_title(rest).await {
        Ok(recorded) => {
            let text = state.texts().session_name_set.replace("{name}", &recorded);
            state.push_notice(text);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// The notice `/name` shows with no text: the title the session holds now, or the usage
/// line when it holds none.
pub(crate) fn title_notice(
    current: Option<String>,
    texts: &frank_theme::chat_theme::Look,
) -> String {
    match current {
        Some(current) => texts.session_name_current.replace("{name}", &current),
        None => texts.session_name_usage.clone(),
    }
}

/// `/rewind [N]`. Moves the leaf back `N` user turns, one by default, and redraws the branch that
/// is left.
pub async fn rewind(chat: &Chat, state: &mut ChatState, rest: &str) {
    let turns = match rest.trim() {
        "" => 1,
        text => match text.parse() {
            Ok(turns) => turns,
            Err(_) => {
                state.push_error(format!(
                    "rewind: {} is not a turn count; try /rewind 2",
                    typed(text)
                ));
                return;
            }
        },
    };
    match chat.rewind(turns).await {
        Ok(outcome) => {
            state.reset();
            draw_branch(chat, state);
            let (kept, left) = (seq_range(&outcome.kept_seqs), seq_range(&outcome.removed_seqs));
            // An older daemon still cuts the turns out of the file.
            let notice = if !chat.rewind_undo() {
                format!("rewind: kept seq {kept}, removed seq {left}")
            } else if outcome.removed_seqs.is_empty() {
                format!("rewind: kept seq {kept}, nothing to leave")
            } else {
                format!("rewind: kept seq {kept}, left seq {left} in the session file; project files are not changed; /rewind undo brings them back until you send something")
            };
            state.push_row_notice(notice);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// `/undo [redo]`. Puts back the files the last turn changed and shows one line per file.
pub async fn undo(chat: &Chat, state: &mut ChatState, rest: &str) {
    match crate::commands::undo::text(chat, rest).await {
        Ok(text) => state.push_row_notice(text),
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// `/branch [N]`. Forks the session at seq `N`, the current leaf's seq by default, and draws the
/// child it opens.
pub async fn branch(chat: &Chat, state: &mut ChatState, rest: &str) {
    let seq = match rest.trim() {
        "" => chat.leaf_seq().unwrap_or(0),
        text => match text.parse() {
            Ok(seq) => seq,
            Err(_) => {
                state.push_error(format!(
                    "branch: {} is not an entry seq; try /branch 12",
                    typed(text)
                ));
                return;
            }
        },
    };
    match chat.fork_at(seq).await {
        Ok(fork) => {
            state.reset();
            draw_branch(chat, state);
            let child = chat.session_id().unwrap_or_default();
            let notice = format!(
                "Forked from {} at seq {} into {child}",
                fork.parent_id, fork.seq
            );
            state.push_row_notice(notice);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// The rows a session that just opened adds: the session it was forked from, then one warning for
/// each session file line the store skipped, so a torn tail is visible instead of silently gone.
pub fn push_open_notices(chat: &Chat, state: &mut ChatState) {
    if let Some(parent) = chat.session_parent() {
        state.push_notice(format!("Forked from {parent}"));
    }
    for tombstone in chat.tombstones() {
        state.push_warning(format!(
            "session line {}: {} (skipped)",
            tombstone.line, tombstone.reason
        ));
    }
}

/// A command argument as the user typed it, with control characters as spaces so none reaches the
/// terminal.
fn typed(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// The seqs as one `first-last` span, a single seq as itself, and no seqs as `none`.
fn seq_range(seqs: &[usize]) -> String {
    match (seqs.first(), seqs.last()) {
        (Some(first), Some(last)) if first == last => first.to_string(),
        (Some(first), Some(last)) => format!("{first}-{last}"),
        _ => "none".to_owned(),
    }
}

/// One picker row per user message, in file order: the text on one line on the left, and
/// `Message {n} of {total}` on the right. The row's value is the entry id, which `fork` reopens.
fn fork_rows(messages: &[(String, String)], texts: &frank_theme::chat_theme::Look) -> Vec<PickRow> {
    let total = messages.len();
    messages
        .iter()
        .enumerate()
        .map(|(index, (id, text))| {
            let label = frank_runtime::own_text(text).replace('\n', " ").trim().to_owned();
            PickRow {
                item: SelectItem {
                    value: id.clone(),
                    label: label.clone(),
                    description: Some(
                        texts
                            .fork_message_meta
                            .replace("{n}", &(index + 1).to_string())
                            .replace("{total}", &total.to_string()),
                    ),
                    hint: None,
                    directory: false,
                },
                search: label,
                default: false,
                current: false,
            }
        })
        .collect()
}

/// Moves the warnings the switch's agent build collected into the transcript. Drained after either
/// outcome so a failed switch's warnings do not surface on a later command.
fn push_warnings(chat: &Chat, state: &mut ChatState) {
    for warning in chat.take_warnings() {
        state.push_warning(warning);
    }
}

/// The `/resume` picker's rows for the open picker's scope and sort. The all-projects scope reads
/// every project, and the created sort reorders what the chat's scope lists by creation. The live
/// states come from the daemon, so a row says which sessions hold a turn or wait for one. Each
/// row's daemon path is kept beside it, so the search, preview, rename and delete name the file.
async fn picker_rows(chat: &Chat, state: &mut ChatState) -> Result<Vec<PickRow>> {
    let all_projects = state.session_scope == SessionScope::All;
    let mut sessions = chat.sessions(all_projects).await?;
    let states = chat.live_states().await;
    if state.session_sort == SessionSort::Created {
        sessions.sort_by_key(|session| Reverse(session.created_ms));
    }
    state.session_pick.paths = sessions
        .iter()
        .map(|session| (session.id.clone(), PathBuf::from(&session.path)))
        .collect();
    Ok(session_rows(&sessions, Utc::now(), state.texts(), all_projects, &states))
}

/// The line that says why there is no chat list.
pub(crate) fn unlisted(error: &anyhow::Error) -> String {
    format!("chats could not be listed: {error:#}")
}

/// Says on the open picker's hint row that its rows could not be read again; they stay as they were.
fn hint_unlisted(state: &mut ChatState, error: &anyhow::Error) {
    state.session_pick.notice = Some(unlisted(error));
    state.refresh_session_hint();
}

/// A chat's name, else its first message, on one line, else its id.
pub(crate) fn chat_title(session: &SessionListing) -> String {
    let text = session
        .name
        .as_deref()
        .unwrap_or(frank_runtime::own_text(&session.first_message));
    let line = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        session.id.clone()
    } else {
        line
    }
}

/// One picker row per session: the name, or the first message when it has none, on the left; the
/// kind, `{message_count}` and `{age}` on the right, prefixed with the project in the all-projects
/// scope and with `running` or `queued` when the daemon reports a turn in flight or waiting for a
/// slot. The row's value is the session's id, which `choose` reopens: an id names the same session
/// on any machine, where the listing's path names a file on the daemon's. The row's `search` is
/// the name, the first message, the kind, the project and that word; the fuzzy filter matches it
/// alone. The transcript matches come from the daemon's body search, which `pick_list` appends.
/// In the all-projects scope each project's rows follow one header row, in first-appearance order.
fn session_rows(
    sessions: &[SessionListing],
    now: DateTime<Utc>,
    texts: &frank_theme::chat_theme::Look,
    all_projects: bool,
    states: &HashMap<String, SessionPhase>,
) -> Vec<PickRow> {
    let rows: Vec<PickRow> = sessions
        .iter()
        .map(|session| {
            let busy = states.get(&session.id).and_then(|state| busy_word(*state));
            let kind = session.kind.name();
            let count = session.message_count;
            let age = age(session.activity_ms, now, texts);
            let meta = match busy {
                Some(word) => format!("{word} {kind} {count} {age}"),
                None => format!("{kind} {count} {age}"),
            };
            PickRow {
                item: SelectItem {
                    value: session.id.clone(),
                    label: row_label(
                        session
                            .name
                            .as_deref()
                            .unwrap_or(frank_runtime::own_text(&session.first_message)),
                    ),
                    description: Some(if all_projects {
                        format!("{} {meta}", session.project)
                    } else {
                        meta
                    }),
                    hint: None,
                    directory: false,
                },
                search: session
                    .name
                    .iter()
                    .map(String::as_str)
                    .chain([frank_runtime::own_text(&session.first_message), kind])
                    .chain(all_projects.then_some(session.project.as_str()))
                    .chain([busy.unwrap_or_default()])
                    .collect::<Vec<_>>()
                    .join(" "),
                default: false,
                current: false,
            }
        })
        .collect();
    with_project_headers(sessions, rows, all_projects)
}

/// The word a row leads with for a session the daemon reports holding a turn, or waiting for a
/// slot behind one. An idle session and one the daemon does not hold get none, so the row reads as
/// it always has unless there is something to act on.
fn busy_word(state: SessionPhase) -> Option<&'static str> {
    match state {
        SessionPhase::Running
        | SessionPhase::Reading
        | SessionPhase::Generating
        | SessionPhase::Queued
        | SessionPhase::AwaitingApproval
        | SessionPhase::WaitingOnAsk => Some(state.name()),
        SessionPhase::Idle
        | SessionPhase::Unloaded
        | SessionPhase::Error
        | SessionPhase::CutOff
        | SessionPhase::Unknown => None,
    }
}

/// The picker row text with control characters as spaces, trimmed to one line. The name and the
/// first message both pass through it, so a pasted line break cannot split a row.
fn row_label(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Rebuilds the open `/resume` picker's rows from the daemon, keeping the highlighted row.
pub async fn refetch(chat: &Chat, state: &mut ChatState, max_visible: usize) {
    match picker_rows(chat, state).await {
        Ok(rows) => state.replace_pick_rows(rows, max_visible),
        Err(error) => hint_unlisted(state, &error),
    }
}

/// Starts the body search for the picker's query: the session files whose transcripts hold it, under
/// the picker's scope. A search already running keeps the box's latest text as the next query, so
/// one search is in flight at a time. Blank queries and an open rename start nothing.
pub fn search_body(
    chat: &Chat,
    state: &mut ChatState,
) -> Option<JoinHandle<Result<SessionSearchReply>>> {
    let query = state.pick_query()?.to_owned();
    if state.session_pick.rename.is_some() {
        return None;
    }
    if query.trim().is_empty() {
        state.session_pick.body = None;
        return None;
    }
    if state.session_pick.search_in_flight {
        state.session_pick.pending_query = Some(query);
        return None;
    }
    let all_projects = state.session_scope == SessionScope::All;
    state.session_pick.search_in_flight = true;
    state.session_pick.search_all = all_projects;
    Some(chat.begin_session_search(query, all_projects))
}

/// Stores the body search that ended when its query is still the box's text, shows the rows it
/// matched, and starts the next search when the box moved on while it ran.
pub fn finish_search(
    chat: &Chat,
    state: &mut ChatState,
    joined: Result<Result<SessionSearchReply>, JoinError>,
    max_visible: usize,
) -> Option<JoinHandle<Result<SessionSearchReply>>> {
    state.session_pick.search_in_flight = false;
    let moved = state.session_pick.pending_query.take().is_some();
    let mut again = moved;
    match joined {
        Ok(Ok(reply)) => {
            again |= state.pick_query() != Some(reply.query.as_str());
            if state.pick_query() == Some(reply.query.as_str()) {
                if reply.catching_up {
                    state.session_pick.notice = Some(state.texts().session_catching_up.clone());
                }
                state.session_pick.body = Some(BodyMatch {
                    query: reply.query,
                    paths: reply.paths.into_iter().collect(),
                    indexed: reply.indexed,
                    all_projects: state.session_pick.search_all,
                });
            }
        }
        Ok(Err(error)) => state.session_pick.notice = Some(format!("{error:#}")),
        // `/new` aborted the read: there is nothing to tell.
        Err(error) if error.is_cancelled() => {}
        Err(error) => state.session_pick.notice = Some(error.to_string()),
    }
    // The next search sets the in-flight flag before the rows are rebuilt, so the empty row reads as searching.
    let next = if again { search_body(chat, state) } else { None };
    state.sync_pick(max_visible);
    next
}

/// The preview the highlighted row needs now, unless its answer is cached. The preview shows when
/// the picker's preview is on. Returns the cache key and the job that answers it.
pub fn preview_highlighted(
    chat: &Chat,
    state: &mut ChatState,
) -> Option<(String, JoinHandle<Result<SessionPreviewReply>>)> {
    if !state.session_pick.preview {
        return None;
    }
    let (id, path) = state.highlighted_path()?;
    let query = state.pick_query().unwrap_or_default().to_owned();
    let all_projects = state.session_scope == SessionScope::All;
    let hit = state.session_pick.hit_query(&path, &query, all_projects);
    let key = preview_key(&id, hit.as_deref());
    if state.session_pick.previews.contains_key(&key) {
        return None;
    }
    Some((key, chat.begin_session_preview(path, hit)))
}

/// Turns the picker's preview on or off. Off on every open; on, it reads the highlighted row.
pub fn toggle_preview(
    chat: &Chat,
    state: &mut ChatState,
) -> Option<(String, JoinHandle<Result<SessionPreviewReply>>)> {
    state.session_pick.preview = !state.session_pick.preview;
    let job = preview_highlighted(chat, state);
    state.refresh_session_hint();
    job
}

/// Stores the preview that ended under its cache key, or shows the failure on the hint row.
pub fn finish_preview(
    state: &mut ChatState,
    key: String,
    joined: Result<Result<SessionPreviewReply>, JoinError>,
) {
    match joined {
        Ok(Ok(reply)) => {
            state.session_pick.previews.insert(key, reply);
        }
        Ok(Err(error)) => state.session_pick.notice = Some(format!("{error:#}")),
        // `/new` aborted the read: there is nothing to tell.
        Err(error) if error.is_cancelled() => {}
        Err(error) => state.session_pick.notice = Some(error.to_string()),
    }
    state.refresh_session_hint();
}

/// Enters rename mode on the highlighted row: the box holds the row's name, and the query it held
/// is kept to restore.
pub fn start_rename(state: &mut ChatState, max_visible: usize) {
    if state.session_pick.rename.is_some() {
        return;
    }
    let Some(row) = state.highlighted_session() else {
        return;
    };
    let id = row.value.clone();
    let name = row.label.clone();
    let saved_query = state.pick_query().unwrap_or_default().to_owned();
    state.session_pick.rename = Some(RenameDraft { id, saved_query });
    state.set_input_text(&name);
    state.sync_pick(max_visible);
}

/// Leaves rename mode without saving, and restores the query the box held.
pub fn cancel_rename(state: &mut ChatState, max_visible: usize) {
    if let Some(draft) = state.session_pick.rename.take() {
        restore_query(state, &draft.saved_query, max_visible);
    }
}

/// Puts the query back in the box and refilters the rows under it.
fn restore_query(state: &mut ChatState, query: &str, max_visible: usize) {
    state.set_input_text(query);
    state.sync_pick(max_visible);
}

/// Saves the rename the box holds. The open chat's own session is renamed through the chat's
/// `set_session_name`; any other session through a job, returned for the loop to poll. Either way
/// the query is restored and the rows refetched.
pub async fn commit_rename(
    chat: &Chat,
    state: &mut ChatState,
    max_visible: usize,
) -> Option<JoinHandle<Result<String>>> {
    let draft = state.session_pick.rename.take()?;
    let name = state.pick_query().unwrap_or_default().trim().to_owned();
    let path = state.session_pick.paths.get(&draft.id).cloned();
    restore_query(state, &draft.saved_query, max_visible);
    let job = match path {
        Some(path) if chat.session_file().as_deref() == Some(path.as_path()) => {
            if let Err(error) = chat.set_session_name(&name).await {
                state.session_pick.notice = Some(format!("{error:#}"));
            }
            None
        }
        Some(path) => Some(chat.begin_session_rename(path, name)),
        None => None,
    };
    refetch(chat, state, max_visible).await;
    job
}

/// Shows the rename job's failure on the hint row, and refetches the rows on success.
pub async fn finish_rename(
    chat: &Chat,
    state: &mut ChatState,
    joined: Result<Result<String>, JoinError>,
    max_visible: usize,
) {
    match joined {
        Ok(Ok(_)) => refetch(chat, state, max_visible).await,
        Ok(Err(error)) => state.session_pick.notice = Some(format!("{error:#}")),
        Err(error) => state.session_pick.notice = Some(error.to_string()),
    }
    state.refresh_session_hint();
}

/// One ctrl+d on the highlighted row. The open chat's own session is never deleted; any other row
/// is armed on the first press and deleted on the second. Returns the delete job on the second.
pub fn delete_press(
    chat: &Chat,
    state: &mut ChatState,
) -> Option<JoinHandle<Result<Vec<PathBuf>>>> {
    let (id, path) = state.highlighted_path()?;
    if chat.session_file().as_deref() == Some(path.as_path()) {
        state.session_pick.armed_delete = None;
        state.session_pick.notice = Some(state.texts().session_delete_current.clone());
        state.refresh_session_hint();
        return None;
    }
    if state.session_pick.armed_delete.as_deref() == Some(id.as_str()) {
        state.session_pick.armed_delete = None;
        state.refresh_session_hint();
        return Some(chat.begin_session_delete(path));
    }
    state.session_pick.armed_delete = Some(id);
    state.refresh_session_hint();
    None
}

/// Refetches the rows after a delete, or shows its failure on the hint row.
pub async fn finish_delete(
    chat: &Chat,
    state: &mut ChatState,
    joined: Result<Result<Vec<PathBuf>>, JoinError>,
    max_visible: usize,
) {
    match joined {
        Ok(Ok(_)) => refetch(chat, state, max_visible).await,
        Ok(Err(error)) => state.session_pick.notice = Some(format!("{error:#}")),
        Err(error) => state.session_pick.notice = Some(error.to_string()),
    }
    state.refresh_session_hint();
}

/// How long before `now` a session's last message was, in one unit: pi `formatSessionDate`
/// (session-selector.ts). A session with no readable time reads as `now`.
pub(crate) fn age(activity_ms: u64, now: DateTime<Utc>, texts: &frank_theme::chat_theme::Look) -> String {
    if activity_ms == 0 {
        return texts.age_now.clone();
    }
    let mins = now.timestamp_millis().saturating_sub_unsigned(activity_ms) / 60_000;
    if mins < 1 {
        return texts.age_now.clone();
    }
    let hours = mins / 60;
    let days = hours / 24;
    let (count, unit) = if mins < 60 {
        (mins, &texts.age_minutes)
    } else if hours < 24 {
        (hours, &texts.age_hours)
    } else if days < 7 {
        (days, &texts.age_days)
    } else if days < 30 {
        (days / 7, &texts.age_weeks)
    } else if days < 365 {
        (days / 30, &texts.age_months)
    } else {
        (days / 365, &texts.age_years)
    };
    unit.replace("{n}", &count.to_string())
}

