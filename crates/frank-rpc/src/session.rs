//! The stdio RPC dispatcher, with no stdin and no stdout: one `RpcCommand` in, its response data
//! out, and a turn body a caller can drive.
//!
//! `frank --mode rpc` frames these over stdin and stdout ([`crate::protocol`] section 2), and the
//! daemon runs the same commands against a session it holds through `Op::Rpc`, so the dispatch
//! lives here once rather than in each mode.
//!
//! Source: pi `packages/coding-agent/src/modes/rpc/rpc-mode.ts@746d995`, moved out of
//! `frank-modes::rpc` so both the mode and the daemon serve one dispatcher.

use anyhow::{Context as _, Result, anyhow, bail};
use frank_types::{AgentEvent, AssistantMessage, StopReason, ThinkingLevel};
use serde_json::{Value, json, to_value};
use tokio_util::sync::CancellationToken;

use crate::commands::entries::RpcCommand;
use crate::handlers::stdio;
use crate::port::{CompactError, CompactionFailed, ModelChoice, Navigated, RpcChat, TranscriptView, TreeError};
use crate::protocol::{MirrorParts, QueuedTexts, RpcResponse, RpcSessionState, StreamingBehavior};
use crate::window::tail_pages;

/// A parsed line: the request id, the command's wire name, and the command.
type Parsed = (Option<Value>, String, RpcCommand);

/// Reads one line as a command, returning a response for malformed input.
pub fn parse(line: &str) -> std::result::Result<Parsed, Box<RpcResponse>> {
    let value: Value = serde_json::from_str(line).map_err(|error| {
        Box::new(RpcResponse::failed(
            None,
            "parse",
            format!("Failed to parse command: {error}"),
        ))
    })?;
    let id = value.get("id").cloned();
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match serde_json::from_value::<RpcCommand>(value) {
        Ok(command) => Ok((id, kind, command)),
        Err(error) => Err(Box::new(RpcResponse::failed(
            id,
            kind.as_str(),
            format!("Failed to parse command: {error}"),
        ))),
    }
}

/// Serves one command on an idle chat. `Ok` is the response's data; `Err` is the failed response's
/// text. `NewSession` and `SwitchSession` need the chat mutable, so [`idle_mut`] takes them, and a
/// caller that sends either here gets an error rather than a crash.
pub async fn idle(
    chat: &mut impl RpcChat,
    kind: &str,
    command: RpcCommand,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    match command {
        // The caller starts the turn for a prompt, and `idle_mut` takes the two that mutate.
        RpcCommand::Prompt(_) => stdio::prompt::idle(kind),
        RpcCommand::NewSession(_) => stdio::new_session::idle(kind),
        RpcCommand::SwitchSession(_) => stdio::switch_session::idle(kind),
        RpcCommand::Steer(steer) => stdio::steer::idle(chat, steer),
        RpcCommand::FollowUp(follow_up) => stdio::follow_up::idle(chat, follow_up),
        RpcCommand::Abort(_) => Ok(stdio::abort::idle()),
        RpcCommand::ClearQueue(clear) => Ok(stdio::clear_queue::idle(chat, clear)),
        RpcCommand::PromoteFollowUp(promote) => Ok(stdio::promote_follow_up::idle(chat, promote)),
        RpcCommand::GetState(get_state) => stdio::get_state::idle(chat, get_state).await,
        RpcCommand::SetModel(set) => stdio::set_model::run(&*chat, set).await,
        RpcCommand::CycleModel(cycle) => stdio::cycle_model::idle(chat, cycle).await,
        RpcCommand::GetAvailableModels(get) => stdio::get_available_models::idle(chat, get),
        RpcCommand::SetThinkingLevel(set) => stdio::set_thinking_level::run(&*chat, set),
        RpcCommand::CycleThinkingLevel(cycle) => stdio::cycle_thinking_level::idle(chat, cycle),
        RpcCommand::GetAvailableThinkingLevels(get) => {
            stdio::get_available_thinking_levels::idle(chat, get)
        }
        RpcCommand::SetSteeringMode(set) => stdio::set_steering_mode::idle(chat, set),
        RpcCommand::SetFollowUpMode(set) => stdio::set_follow_up_mode::idle(chat, set),
        RpcCommand::Compact(compact) => stdio::compact::idle(chat, compact, cancel).await,
        RpcCommand::Handoff(handoff) => stdio::handoff::idle(chat, handoff, cancel).await,
        RpcCommand::SetAutoCompaction(set) => stdio::set_auto_compaction::idle(chat, set),
        RpcCommand::SetAutoRetry(set) => stdio::set_auto_retry::idle(chat, set),
        RpcCommand::AbortRetry(_) => stdio::abort_retry::idle(kind),
        RpcCommand::Bash(bash) => stdio::bash::idle(chat, bash, cancel).await,
        RpcCommand::AbortBash(_) => stdio::abort_bash::idle(kind),
        RpcCommand::GetSessionStats(_) => stdio::get_session_stats::idle(kind),
        RpcCommand::Btw(btw) => stdio::btw::idle(chat, btw, cancel).await,
        RpcCommand::CancelBtw(_) => stdio::cancel_btw::idle(kind),
        RpcCommand::ExportHtml(export) => stdio::export_html::idle(chat, export),
        RpcCommand::Share(share) => stdio::share::idle(chat, share).await,
        RpcCommand::GetLastAssistantText(get) => stdio::get_last_assistant_text::idle(chat, get).await,
        RpcCommand::SetSessionName(_) => stdio::set_session_name::idle(kind),
        RpcCommand::SetLabel(_) => stdio::set_label::idle(kind),
        RpcCommand::DeleteSession(_) => stdio::delete_session::idle(kind),
        RpcCommand::SetSessionTitle(set) => stdio::set_session_title::idle(chat, set),
        RpcCommand::Rewind(rewind) => stdio::rewind::idle(chat, rewind),
        RpcCommand::Undo(undo) => stdio::undo::idle(chat, undo).await,
        RpcCommand::BranchAt(branch) => stdio::branch_at::idle(chat, branch),
        RpcCommand::SetPlan(_) => stdio::set_plan::idle(kind),
        RpcCommand::SetVibe(_) => stdio::set_vibe::idle(kind),
        RpcCommand::SetFastMode(_) => stdio::set_fast_mode::idle(kind),
        RpcCommand::Subagents(_) => stdio::subagents::idle(kind),
        RpcCommand::SetAdvisor(set) => stdio::set_advisor::idle(chat, set),
        RpcCommand::Freeze(op) => stdio::freeze::idle(chat, op),
        RpcCommand::GetMessages(get) => stdio::get_messages::idle(chat, get).await,
        RpcCommand::GetCommands(get) => stdio::get_commands::idle(chat, get),
        RpcCommand::CheckCommands(check) => stdio::check_commands::read_only(chat, check),
        RpcCommand::GetTree(get) => stdio::get_tree::idle(chat, get).await,
        RpcCommand::GetForkMessages(get) => stdio::get_fork_messages::idle(chat, get),
        RpcCommand::GetEntries(get) => stdio::get_entries::idle(chat, get).await,
        RpcCommand::BranchMessages(get) => stdio::branch_messages::idle(chat, get),
        RpcCommand::LeafId(get) => stdio::leaf_id::idle(chat, get),
        RpcCommand::SessionLines(get) => stdio::session_lines::idle(chat, get).await,
        RpcCommand::JobSummaries(get) => stdio::job_summaries::idle(chat, get),
        RpcCommand::SessionFiles(get) => stdio::session_files::idle(chat, get).await,
        RpcCommand::SearchSessionFiles(search) => {
            stdio::search_session_files::idle(chat, search).await
        }
        RpcCommand::PreviewSessionFile(preview) => {
            stdio::preview_session_file::idle(chat, preview).await
        }
        RpcCommand::RenameSessionFile(rename) => stdio::rename_session_file::idle(chat, rename),
        RpcCommand::DeleteSessionFile(delete) => stdio::delete_session_file::idle(chat, delete),
        RpcCommand::GetGoalPrompt(get) => stdio::get_goal_prompt::idle(chat, get),
        RpcCommand::SetGoal(set) => stdio::set_goal::idle(chat, set),
        RpcCommand::GetProfile(get) => stdio::get_profile::idle(chat, get),
        RpcCommand::Mirror(mirror) => stdio::mirror::idle(chat, mirror),
        RpcCommand::RunExtension(run) => stdio::run_extension::idle(chat, run, cancel).await,
        RpcCommand::Fork(_) => stdio::fork::idle(kind),
        RpcCommand::Clone(_) => stdio::clone::idle(kind),
        RpcCommand::Navigate(_) => stdio::navigate::idle(kind),
        RpcCommand::NavigateSummarized(_) => stdio::navigate_summarized::idle(kind),
        RpcCommand::LeavesMessages(_) => stdio::leaves_messages::idle(kind),
        RpcCommand::SetProfile(_) => stdio::set_profile::idle(kind),
        RpcCommand::Reload(_) => stdio::reload::idle(kind),
        RpcCommand::Unknown => bail!("Unknown command: {kind}"),
    }
}

/// Whether an idle command only reads the chat, so it is served from the chat other holders share
/// instead of taking it. The picker's listing, search and preview read the session tree and the index,
/// and take nothing while they wait.
pub fn is_read_only(command: &RpcCommand) -> bool {
    matches!(
        command,
        RpcCommand::Mirror(_)
            | RpcCommand::GetMessages(_)
            | RpcCommand::CheckCommands(_)
            | RpcCommand::SessionFiles(_)
            | RpcCommand::SearchSessionFiles(_)
            | RpcCommand::PreviewSessionFile(_)
    )
}

/// Serves a command [`is_read_only`] accepts from a shared chat.
pub async fn read_only(
    chat: &impl RpcChat,
    kind: &str,
    command: RpcCommand,
) -> Result<Option<Value>> {
    match command {
        RpcCommand::Mirror(mirror) => stdio::mirror::idle(chat, mirror),
        RpcCommand::GetMessages(get) => stdio::get_messages::idle(chat, get).await,
        RpcCommand::CheckCommands(check) => stdio::check_commands::read_only(chat, check),
        RpcCommand::SessionFiles(get) => stdio::session_files::idle(chat, get).await,
        RpcCommand::SearchSessionFiles(search) => {
            stdio::search_session_files::idle(chat, search).await
        }
        RpcCommand::PreviewSessionFile(preview) => {
            stdio::preview_session_file::idle(chat, preview).await
        }
        _ => bail!("{kind} is not a read-only command"),
    }
}

/// Serves one idle command, taking the two that need the chat mutable: a new session replaces it,
/// and a switch loads another one into it.
pub async fn idle_mut(
    chat: &mut impl RpcChat,
    kind: &str,
    command: RpcCommand,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    match command {
        RpcCommand::NewSession(new_session) => {
            stdio::new_session::idle_mut(chat, new_session).await
        }
        RpcCommand::SwitchSession(switch) => stdio::switch_session::idle_mut(chat, switch).await,
        RpcCommand::Fork(fork) => stdio::fork::idle_mut(chat, fork),
        RpcCommand::Clone(clone) => stdio::clone::idle_mut(chat, clone),
        RpcCommand::SetSessionName(set) => stdio::set_session_name::idle_mut(chat, set),
        RpcCommand::SetLabel(set) => stdio::set_label::idle_mut(chat, set),
        RpcCommand::DeleteSession(delete) => stdio::delete_session::idle_mut(chat, delete).await,
        RpcCommand::SetPlan(set) => stdio::set_plan::idle_mut(chat, set).await,
        RpcCommand::SetVibe(set) => stdio::set_vibe::idle_mut(chat, set).await,
        RpcCommand::SetFastMode(set) => stdio::set_fast_mode::run(&*chat, set).await,
        RpcCommand::Subagents(subagents) => stdio::subagents::idle_mut(chat, subagents).await,
        RpcCommand::Navigate(navigate) => stdio::navigate::idle_mut(chat, navigate).await,
        RpcCommand::NavigateSummarized(navigate) => {
            stdio::navigate_summarized::idle_mut(chat, navigate, cancel).await
        }
        RpcCommand::LeavesMessages(leaves) => stdio::leaves_messages::idle_mut(chat, leaves),
        RpcCommand::Reload(reload) => stdio::reload::idle_mut(chat, reload).await,
        RpcCommand::SetProfile(set) => stdio::set_profile::idle_mut(chat, set).await,
        command => idle(chat, kind, command, cancel).await,
    }
}

/// Answers a line read while a turn runs. `steer`, `follow_up`, `abort`, `clear_queue`, `promote_follow_up` and every
/// `prompt` is served: one with a `streamingBehavior` queues as that behaviour says, and a plain one queues
/// as a follow-up. `mirror`, `get_profile`, `session_files`, `set_thinking_level`,
/// `cycle_thinking_level` and `reload` (the shared generation; the agent rebuild waits for the turn's end)
/// act on the chat, and `get_messages` pages the transcript the chat holds; every other command gets
/// the busy error. The daemon answers `get_state` itself, from [`state`], so it holds no chat meanwhile. `set_model`, `set_thinking_level` and `set_fast_mode`
/// apply at once through the handlers an idle chat runs: a model or level is the reply's next request, and the
/// answer names the model and level that took effect. `abort` is the one reply that waits: its response is
/// returned, and the caller writes it once the turn has stopped, so a `prompt` sent after it finds the
/// session idle. `clone` and `share` copy or seal only what the session has saved, and vibe, plan, subagents and
/// profile apply before the next message. Every reply due now goes through `out`.
pub async fn busy_line(
    chat: &impl RpcChat,
    token: &CancellationToken,
    parsed: std::result::Result<Parsed, Box<RpcResponse>>,
    out: &mut dyn FnMut(RpcResponse),
) -> Result<Option<RpcResponse>> {
    let (id, kind, command) = match parsed {
        Ok(parsed) => parsed,
        Err(response) => {
            out(*response);
            return Ok(None);
        }
    };
    let outcome = match command {
        RpcCommand::Steer(steer) => stdio::steer::idle(chat, steer),
        RpcCommand::Prompt(prompt)
            if matches!(prompt.streaming_behavior, Some(StreamingBehavior::Steer)) =>
        {
            stdio::prompt::busy_steer(chat, prompt)
        }
        RpcCommand::FollowUp(follow_up) => stdio::follow_up::idle(chat, follow_up),
        RpcCommand::Prompt(prompt)
            if matches!(prompt.streaming_behavior, Some(StreamingBehavior::FollowUp)) =>
        {
            stdio::prompt::busy_follow_up(chat, prompt)
        }
        // A plain message sent while a turn runs queues as a follow-up (#672: the chat sends plain messages).
        RpcCommand::Prompt(prompt) if prompt.streaming_behavior.is_none() => {
            stdio::prompt::busy_follow_up(chat, prompt)
        }
        RpcCommand::Abort(_) => {
            token.cancel();
            return Ok(Some(RpcResponse::ok(id, kind.as_str(), None)));
        }
        RpcCommand::ClearQueue(clear) => Ok(stdio::clear_queue::idle(chat, clear)),
        RpcCommand::PromoteFollowUp(promote) => Ok(stdio::promote_follow_up::idle(chat, promote)),
        RpcCommand::Mirror(mirror) => stdio::mirror::busy(chat, mirror),
        RpcCommand::GetMessages(get) => stdio::get_messages::idle(chat, get).await,
        // A held run asks this before its first turn, and a turn may already be running; it only reads the chat.
        RpcCommand::CheckCommands(check) => stdio::check_commands::read_only(chat, check),
        RpcCommand::GetProfile(get_profile) => stdio::get_profile::busy(chat, get_profile),
        // A side question runs beside the turn, which takes a session entry to hold its answer
        // and its cancel; only the daemon, which owns one, serves it.
        RpcCommand::Btw(_) | RpcCommand::CancelBtw(_) => stdio::cancel_btw::busy(kind.as_str()),
        RpcCommand::SessionFiles(session_files) => {
            stdio::session_files::busy(chat, session_files).await
        }
        RpcCommand::SearchSessionFiles(search) => {
            stdio::search_session_files::idle(chat, search).await
        }
        RpcCommand::PreviewSessionFile(preview) => {
            stdio::preview_session_file::idle(chat, preview).await
        }
        RpcCommand::RenameSessionFile(rename) => stdio::rename_session_file::idle(chat, rename),
        RpcCommand::DeleteSessionFile(delete) => stdio::delete_session_file::idle(chat, delete),
        // A thinking level is stored at once and the run's next model request reads it, so a turn
        // takes the change as it runs.
        RpcCommand::CycleThinkingLevel(cycle) => stdio::cycle_thinking_level::idle(chat, cycle),
        // A `/reload` while a turn runs swaps the shared generation now and leaves the agent
        // rebuild for the turn's end, instead of refusing: the run holds the agent, and the
        // surfaces this answers with are the ones the next turn reads.
        RpcCommand::Reload(_) => stdio::reload::busy(chat),
        // A title, the advisor flag and an export touch no model, tool or prompt, so they run beside the reply.
        RpcCommand::SetAdvisor(set) => stdio::set_advisor::idle(chat, set),
        // The edit limit is read at each write, so a change applies to the reply's next tool call.
        RpcCommand::Freeze(op) => stdio::freeze::idle(chat, op),
        RpcCommand::SetSessionTitle(set) => stdio::set_session_title::idle(chat, set),
        RpcCommand::ExportHtml(export) => stdio::export_html::idle(chat, export),
        // A model, a level or fast mode applies now, so the reply's next request uses it: the idle handlers run as they do.
        RpcCommand::SetModel(set) => stdio::set_model::run(chat, set).await,
        RpcCommand::SetThinkingLevel(set) => stdio::set_thinking_level::run(chat, set),
        RpcCommand::SetFastMode(set) => stdio::set_fast_mode::run(chat, set).await,
        // Clone and share read what the session holds as saved; vibe, plan, subagents and profile only stage
        // their change, which the turn's end applies, so none of them replaces the agent the turn holds.
        RpcCommand::Clone(_) => stdio::clone::busy(chat),
        RpcCommand::Share(share) => stdio::share::idle(chat, share).await,
        RpcCommand::Subagents(subagents) => stdio::subagents::busy(chat, subagents),
        RpcCommand::SetVibe(set) => stdio::set_vibe::busy(chat, set),
        RpcCommand::SetPlan(set) => stdio::set_plan::busy(chat, set),
        RpcCommand::SetProfile(set) => stdio::set_profile::busy(chat, set),
        _ => Err(anyhow!("session is busy: {kind} needs an idle session")),
    };
    let response = match outcome {
        Ok(data) => RpcResponse::ok(id, kind.as_str(), data),
        Err(error) => RpcResponse::failed(id, kind.as_str(), format!("{error:#}")),
    };
    out(response);
    Ok(None)
}

/// Runs one turn for `message`, reporting every agent event to `on_event`. `Chat` is not `Send`, so
/// the turn runs on the caller's thread and nothing spawns it. The warnings the run collected and
/// a failed compaction go to stderr here, so every caller reports them the same way.
pub async fn run_turn(
    chat: &impl RpcChat,
    source: frank_types::PromptSource,
    message: &str,
    images: Vec<frank_types::ImageContent>,
    token: &CancellationToken,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<Option<CompactionFailed>> {
    let outcome = chat
        .send_images_from(source, message, images, token, on_event)
        .await;
    report_turn(chat, &outcome);
    outcome
}

/// Runs the notices of background jobs that settled as one wake turn. It goes through
/// `send_messages`, which keeps the consecutive wake count, so a job that keeps waking stops at
/// the cap.
pub async fn run_wake(
    chat: &impl RpcChat,
    messages: Vec<frank_types::Message>,
    token: &CancellationToken,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<Option<CompactionFailed>> {
    let outcome = chat.send_messages(messages, token, on_event).await;
    report_turn(chat, &outcome);
    outcome
}

/// Prints what a turn left to say, as `run_turn` and `run_wake` do.
pub fn report_turn(chat: &impl RpcChat, outcome: &Result<Option<CompactionFailed>>) {
    print_warnings(chat);
    if let Ok(Some(failure)) = outcome {
        eprintln!("frank: warning: {failure}");
    }
}

/// Snapshot of the chat for `get_state`, as of this call. `streaming` is true only while a turn runs.
/// The future borrows nothing from the chat, so a caller can give its hold up while the count is read.
pub fn state<C: RpcChat>(
    chat: &C,
    streaming: bool,
) -> impl Future<Output = Result<RpcSessionState>> + use<C> {
    let count = chat.message_count();
    let mut state = RpcSessionState {
        model: chat.model_row(),
        thinking_level: chat.thinking().1.name().to_owned(),
        is_streaming: streaming,
        is_compacting: chat.is_compacting(),
        steering_mode: chat.steering_mode(),
        follow_up_mode: chat.follow_up_mode(),
        session_file: chat
            .session_file()
            .map(|path| path.to_string_lossy().into_owned()),
        session_id: chat.session_id(),
        session_name: chat.session_name(),
        auto_compaction_enabled: chat.auto_compaction_enabled(),
        message_count: 0,
        pending_message_count: chat.pending_message_count(),
    };
    async move {
        state.message_count = count.await?;
        Ok(state)
    }
}

/// The level after `current` in `levels`, wrapping to the first. A `current` that `levels` lacks
/// starts at the first.
pub(crate) fn next_level(
    levels: &[ThinkingLevel],
    current: ThinkingLevel,
) -> Option<ThinkingLevel> {
    let after = levels
        .iter()
        .position(|level| *level == current)
        .map_or(0, |index| index + 1);
    levels.get(after).or(levels.first()).copied()
}

pub(crate) fn compact_text(error: CompactError) -> String {
    match error {
        CompactError::Nothing(reason) => reason.to_string(),
        CompactError::Already => "already compacted".to_owned(),
        CompactError::Cancelled => "compaction cancelled".to_owned(),
        CompactError::Failed(text) => text,
    }
}

/// Pi skips an aborted reply that has no content when it looks for the last assistant text.
pub(crate) fn is_empty_abort(reply: &AssistantMessage) -> bool {
    reply.stop_reason == StopReason::Aborted && reply.content.is_empty()
}

/// The ACK for a queued message: `id` is the id the message is queued under, which the chat keeps on its
/// queued row to drop the message by.
pub(crate) fn queued(id: &str) -> Option<Value> {
    Some(json!({"disposition": "queued", "id": id}))
}

pub(crate) fn not_cancelled() -> Option<Value> {
    Some(json!({"cancelled": false}))
}

/// Reports the steering and follow-up texts the clear dropped, and the ids it dropped by id. `dropped`
/// marks the reply as this daemon's: an older daemon answers bare empty lists without it.
pub(crate) fn clear_queue(chat: &impl RpcChat, only: Option<QueuedTexts>) -> Option<Value> {
    let (steering, follow_up, steering_ids, follow_up_ids) = match only {
        Some(only) => {
            let (steering, follow_up) = chat.clear_queued(&only.steering, &only.follow_up);
            let (steering_ids, follow_up_ids) =
                chat.clear_queued_ids(&only.steering_ids, &only.follow_up_ids);
            (steering, follow_up, steering_ids, follow_up_ids)
        }
        None => {
            let (steering, follow_up) = chat.clear_queues();
            (steering, follow_up, Vec::new(), Vec::new())
        }
    };
    Some(json!({
        "steering": steering,
        "followUp": follow_up,
        "steeringIds": steering_ids,
        "followUpIds": follow_up_ids,
        "dropped": true,
    }))
}

/// Frank's own command: moves the newest queued follow-up to the steering queue.
pub(crate) fn promote_follow_up(chat: &impl RpcChat) -> Option<Value> {
    Some(json!({"promoted": chat.promote_follow_up()}))
}

pub(crate) fn print_warnings(chat: &impl RpcChat) {
    for warning in chat.take_warnings() {
        eprintln!("{warning}");
    }
}

/// Every `/fork` picker row: one per user message, the entry id and the text.
pub(crate) fn fork_rows(chat: &impl RpcChat) -> anyhow::Result<Vec<Value>> {
    let mut runs = chat.transcript_tails(&[TranscriptView::Forks], &mut |_, _| 0)?;
    Ok(runs.pop().unwrap_or_default())
}

/// The id a session entry carries at the top level, which `get_entries` resumes after. An entry of a
/// type not listed here has no id to resume after.
pub(crate) fn entry_id(entry: &Value) -> Option<&str> {
    let known = matches!(
        entry.get("type")?.as_str()?,
        "message"
            | "model_change"
            | "thinking_level_change"
            | "compaction"
            | "branch_summary"
            | "session_info"
            | "label"
            | "request_envelope"
            | "call"
            | "bash_execution"
            | "goal"
            | "brief_amend"
            | "fixed_context_note"
            | "system_prompt"
            | "custom_message"
            | "custom"
            | "profile_applied"
            | "experimental_context_notes"
    );
    if known {
        entry.get("id")?.as_str()
    } else {
        None
    }
}

/// What a move to another entry hands back.
pub(crate) fn navigated(moved: &Navigated) -> Value {
    json!({"editorText": moved.editor_text})
}

/// A tree error's text, for the failed response.
pub(crate) fn tree_text(error: TreeError) -> String {
    match error {
        TreeError::Cancelled => "the branch summary was cancelled".to_owned(),
        TreeError::Failed(text) => text,
    }
}

fn choice_rows(models: &[ModelChoice]) -> Vec<Value> {
    models
        .iter()
        .map(|model| json!({"provider": model.provider, "id": model.id, "name": model.name, "windowTokens": model.window_tokens, "reasoning": model.reasoning, "cost": model.cost, "input": model.input, "maxTokens": model.max_tokens, "accounts": model.accounts}))
        .collect()
}

/// The whole read view a client mirrors. One request, so a client refresh costs one round trip
/// rather than one per field, and every field is read on the session's own thread.
///
/// The transcript rides once, as `messages`. `control` and `roster` are the small derived pieces a
/// client needs to draw a session it has just joined: the branch entries that are not messages, and
/// the tool results the rosters fold. `entries`, `branchMessages` and `forkMessages` carry the
/// transcript a second time, so they are sent only to a client that named them in `parts`.
///
/// Each transcript view is the newest run of entries that fits `rpc.mirrorMaxBytes`, and its
/// `window` (`messages`), `controlWindow`, `rosterWindow`, `entriesWindow`, `branchWindow` or
/// `forkWindow` says where the run starts, so a reply stays under the record cap whatever the session
/// holds.
pub(crate) fn mirror(
    chat: &impl RpcChat,
    builtin: &[String],
    parts: MirrorParts,
    max_bytes: Option<usize>,
) -> Result<Value> {
    let cap = chat.mirror_max_bytes();
    let mut asked = vec![
        (TranscriptView::Messages, max_bytes),
        (TranscriptView::Control, None),
        (TranscriptView::Roster, None),
    ];
    let extras = [
        (parts.tree, TranscriptView::Tree, "entries", "entriesWindow"),
        (parts.branch, TranscriptView::Branch, "branchMessages", "branchWindow"),
        (parts.fork, TranscriptView::Forks, "forkMessages", "forkWindow"),
    ];
    let extras = extras.into_iter().filter(|extra| extra.0);
    asked.extend(extras.clone().map(|(_, view, _, _)| (view, None)));
    // All views in one call, so an entry several of them hold is read and parsed once.
    let mut pages = tail_pages(chat, &asked, cap)?.into_iter();
    let mut page = || pages.next().context("a transcript view got no page");
    let (window, messages) = page()?;
    let (control_window, control) = page()?;
    let (roster_window, roster) = page()?;
    let (reasoning, level) = chat.thinking();
    let builtin: Vec<&str> = builtin.iter().map(String::as_str).collect();
    let templates = chat.template_rows();
    let models = choice_rows(&chat.available_models()?);
    let catalog = chat.catalog_models()?;
    let skipped_models = to_value(&catalog.skipped)?;
    let catalog = choice_rows(&catalog.rows);
    let default_model = chat
        .default_model()
        .map(|(provider, id)| json!({"provider": provider, "id": id}));
    let levels: Vec<&str> = chat
        .available_thinking_levels()
        .iter()
        .map(|level| level.name())
        .collect();
    let tombstones = chat.tombstones();
    let mut view = json!({
        "session": {
            "id": chat.session_id(),
            "approvalSession": chat.approval_session(),
            "file": chat.session_file(),
            "name": chat.session_name(),
            "parentSession": chat.parent_session(),
            "leafSeq": chat.leaf_seq(),
            "tombstones": tombstones,
        },
        "receipt": chat.receipt()?,
        "model": {"provider": chat.provider(), "id": chat.model_id()},
        "thinking": {
            "reasoning": reasoning,
            "level": level.name(),
            "cacheNotes": chat.thinking_cache_notes()?,
        },
        "contextWindow": chat.context_window(),
        "chain": chat.chain(),
        // The three lists are moved in below: `json!` would copy a value named here.
        "messages": null,
        "window": window,
        "control": null,
        "controlWindow": control_window,
        "roster": null,
        "rosterWindow": roster_window,
        "leafId": chat.leaf_id(),
        "branchFloorMs": chat.branch_message_floor_ms(),
        "lastCall": to_value(chat.last_call()?)?,
        "jobs": chat.job_summaries(),
        "runningJobs": chat.running_jobs(),
        "runningWork": chat.running_work(),
        "templates": templates,
        "skills": chat.skill_rows(),
        "plan": chat.plan_on(),
        "advisor": chat.advisor_on(),
        "goal": chat.goal_settings(),
        "vibe": chat.vibe_on(),
        "fastMode": chat.fast_on(),
        "extensionCommands": to_value(chat.extension_commands(&builtin))?,
        "models": models,
        "catalog": catalog,
        "skippedModels": skipped_models,
        "modelRoles": chat.model_roles(),
        "seatRoles": chat.seat_roles(),
        "sessionDir": chat.session_dir(),
        "hooks": chat.hook_rows()?,
        "extensions": to_value(chat.extensions_view())?,
        "thinkingLevels": levels,
        "magicWords": chat.magic_words(),
        "defaultModel": default_model,
    });
    view["messages"] = messages;
    view["control"] = control;
    view["roster"] = roster;
    for (_, _, list, window_field) in extras {
        let (window, items) = page()?;
        view[list] = items;
        view[window_field] = to_value(window)?;
    }
    Ok(view)
}
