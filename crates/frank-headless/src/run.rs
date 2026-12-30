//! Print mode: one message in, the final reply out.
//!
//! Source: pi `packages/coding-agent/src/modes/print-mode.ts@746d995`, text mode. The run may take
//! several turns (a reply with tool calls, then the answer), and only the final assistant
//! message's text, after that of the paused replies it goes on from, is printed, after the run
//! ends. A reply cut short by the output limit, a
//! provider error, or a cancel exits non-zero with the reason on stderr.

use frank_settings::daemon::DaemonSettings;
use std::io::{IsTerminal, Read};
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use crate::daemon_port::DaemonPort;
use anyhow::{Result, bail};
use frank_lanes::children::{
    LaneProgress, LaneReport, LaneSpawn, LaneSpawnError, LaneSpawner, RunningLane, SpawnedLane,
};
pub use frank_runtime::runtime::SessionFlags;
use frank_fs::path_utils::resolve_read_path;
use frank_session::session::SessionHeader;
use frank_session::session::compaction::assistant_text;
use frank_session::session::lane_report::{StoppedReplies, show_session_hint};
use frank_runtime::SocketLanes;
use frank_runtime::runtime::{TRANSCRIPT_UNWRITTEN, Unsaved};
use frank_rpc::daemon::Limits;
use frank_types::hook::PromptSource;
use frank_types::{AgentEvent, AssistantContent, AssistantMessage, Message, StopReason, UserMessageContent};
use tokio_util::sync::CancellationToken;
mod mentions; pub use mentions::expand_chat_mentions;

/// Refuses a `--name` or `--title` value the session store would refuse, measured against the
/// `session.titleMaxChars` the settings hold. clap's value parser cannot reach the settings, so the
/// command line calls this before a chat is built and prints `Err` as the refusal.
pub fn check_session_name(name: &str, trust_override: Option<bool>) -> Result<(), String> {
    let setup = frank_runtime::runtime::setup::Setup::load(trust_override)
        .map_err(|error| format!("{error:#}"))?;
    let max_len = setup
        .loaded
        .settings
        .get::<frank_settings::session::SessionSettings>()
        .title_max_chars;
    // `/title` makes the text one line and cuts it to the cap, so the command line does the same
    // and then refuses only what a name may not be: a path separator, `..`, a leading `.`, or a
    // text with no ASCII alphanumeric.
    let title = frank_session::session::sanitize_session_title(name, max_len)?;
    frank_session::session::sanitize_session_name(&title, max_len).map(|_| ())
}

/// Sends each of `messages` to the model `model` names, or to the default model, as its own turn in
/// one session, and prints the final reply. `trust_override` is `--approve` or `--no-approve`.
#[allow(clippy::too_many_arguments)]
pub async fn run_print(
    messages: &[String],
    mut images: Vec<frank_types::ImageContent>,
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    cancel: &CancellationToken,
    print_thoughts: bool,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<()> {
    if let Some(held) = crate::held::connect_until(
        cancel,
        model,
        account,
        trust_override,
        flags,
        daemon.as_ref(),
    )
    .await?
    {
        if let Some(line) = held.check_messages(messages).await? {
            bail!("{line}");
        }
        let mut ended = Vec::new();
        let mut produced = Vec::new();
        for message in messages {
            if cancel.is_cancelled() {
                bail!("the run was cancelled before the next message");
            }
            ended.clear();
            produced.clear();
            let turn_error = held
                .prompt(message, std::mem::take(&mut images), cancel, &mut |event: AgentEvent| {
                    print_notes(&event);
                    match event {
                        AgentEvent::MessageEnd { message: done }
                            if pause_notice(&done).is_none() && verdict_notice(&done).is_none() =>
                        {
                            ended.push(done);
                        }
                        AgentEvent::AgentEnd { messages } => produced = messages,
                        _ => {}
                    }
                })
                .await?;
            if let Some(error) = turn_error {
                // The daemon sends no `message_end` for a line it could not write; the run's end still holds it.
                if error.starts_with(TRANSCRIPT_UNWRITTEN)
                    && matches!(produced.last(), Some(Message::Assistant(reply))
                        if !matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted))
                {
                    let session = held.header().and_then(|header| header["id"].as_str());
                    print_answer(&produced, print_thoughts, &whole_reply_hint(session, flags.no_session))?;
                }
                bail!("{error}");
            }
            if let Some(Message::Assistant(reply)) = ended.last()
                && matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted)
            {
                bail!(
                    "the turn ended: {}",
                    failure_text(reply).unwrap_or_default()
                );
            }
        }
        let session = held.header().and_then(|header| header["id"].as_str());
        return print_answer(&ended, print_thoughts, &whole_reply_hint(session, flags.no_session));
    }
    let mut session = None;
    let ran = frank_runtime::runtime::prompt(
        model,
        account,
        trust_override,
        flags,
        messages,
        images,
        cancel,
        &mut |header: &SessionHeader| session = Some(header.id.clone()),
        // The chat prints its fixed-context note itself; only the pause notice is left to print.
        &mut |event| {
            if matches!(event, AgentEvent::MessageEnd { .. }) {
                print_notes(&event);
            }
        },
        Some(lane_spawner(trust_override, daemon).map_err(anyhow::Error::msg)?),
    )
    .await;
    let (produced, failed) = match ran {
        Ok(ran) => ran,
        Err(error) => {
            // The answer goes out although the turn fails on saving it.
            if let Some(lost) = error.downcast_ref::<Unsaved>()
                && !lost.answered.is_empty()
            {
                let hint = whole_reply_hint(session.as_deref(), flags.no_session);
                print_answer(&lost.answered, print_thoughts, &hint)?;
            }
            return Err(error);
        }
    };
    print_answer(&produced, print_thoughts, &whole_reply_hint(session.as_deref(), flags.no_session))?;
    if let Some(failed) = failed {
        eprintln!("frank: warning: {failed}");
    }
    Ok(())
}

/// How stderr says to read the whole of a reply a stream rule stopped.
fn whole_reply_hint(session: Option<&str>, no_session: bool) -> String {
    match session {
        Some(id) if !no_session => show_session_hint(id),
        _ => "the run saved no session, so the rest is not kept".to_owned(),
    }
}

/// Prints the reply `messages` ends in, after the paused replies right before it, which hold the
/// start of the same answer. The replies a stream rule stopped on the way go to stderr first.
fn print_answer(messages: &[Message], print_thoughts: bool, read: &str) -> Result<()> {
    let Some((Message::Assistant(reply), before)) = messages.split_last() else {
        bail!("the model produced no reply");
    };
    let paused = before
        .iter()
        .rev()
        .take_while(|message| {
            matches!(message, Message::Assistant(reply) if reply.stop_reason == StopReason::Pause)
        })
        .count();
    let parts = &before[before.len() - paused..];
    let answer: String = parts
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(part) => Some(part),
            _ => None,
        })
        .chain([reply])
        .map(|part| assistant_text(&part.content))
        .collect();
    let mut stopped = StoppedReplies::default();
    messages.iter().for_each(|message| stopped.push(message));
    eprint!("{}", stopped.notice(&answer, read));
    for message in parts {
        if let Message::Assistant(part) = message {
            print_reply(part, print_thoughts)?;
        }
    }
    print_reply(reply, print_thoughts)
}

/// Prints an assistant reply: its text, and its thinking when `print_thoughts` is set. An error
/// reply fails instead. A refusal prints its refusal line first and does not fail.
fn print_reply(reply: &AssistantMessage, print_thoughts: bool) -> Result<()> {
    if let Some(text) = failure_text(reply) {
        bail!("{text}");
    }
    if reply.stop_reason == StopReason::Refusal {
        println!("{}", refusal_text(reply));
    }
    for block in &reply.content {
        match block {
            AssistantContent::Text(text) => println!("{}", text.text),
            AssistantContent::Thinking(thought)
                if print_thoughts && !thought.thinking.trim().is_empty() =>
            {
                println!("{}", thought.thinking);
            }
            _ => {}
        }
    }
    Ok(())
}
/// Runs a read-only planning turn followed by an execution turn in the same session.
#[allow(clippy::too_many_arguments)]
pub async fn run_plan_yolo(
    message: &str,
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    dial: &str,
    execution_model: Option<&str>,
    cancel: &CancellationToken,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<()> {
    let setup = frank_runtime::runtime::setup::Setup::load(trust_override)?;
    let texts = frank_runtime::prompt::PromptTexts::load(&setup.agent_dir, setup.seed())?;
    let mut chat = frank_runtime::Chat::new(
        model,
        account,
        trust_override,
        flags,
        None,
        None,
        frank_theme::chat_theme::default_task_look()?,
    )
    .await?;
    let result = async {
        chat.set_lane_spawner(lane_spawner(trust_override, daemon).map_err(anyhow::Error::msg)?);
        chat.set_plan(true).await?;
        eprintln!(
            "dial: {dial} (execution model: {})",
            execution_model.unwrap_or("planning model")
        );
        let mut messages = Vec::new();
        chat.send(message, cancel, &mut |event| {
            print_notes(&event);
            if let frank_types::AgentEvent::AgentEnd { messages: produced } = event {
                messages = produced;
            }
        })
        .await?;
        let Some(Message::Assistant(reply)) = messages.last() else {
            bail!("the planning model produced no reply");
        };
        if let Some(text) = failure_text(reply) {
            bail!("planning failed: {text}");
        }
        chat.set_plan(false).await?;
        if let Some(target) = execution_model {
            chat.set_model(target).await?;
        }
        messages.clear();
        chat.send_from(
            PromptSource::Plan,
            frank_runtime::plan::execute_prompt(&texts).trim_end(),
            cancel,
            &mut |event| {
                print_notes(&event);
                if let frank_types::AgentEvent::AgentEnd { messages: produced } = event {
                    messages = produced;
                }
            },
        )
        .await?;
        let Some(Message::Assistant(reply)) = messages.last() else {
            bail!("the execution model produced no reply");
        };
        if let Some(text) = failure_text(reply) {
            bail!("{text}");
        }
        for block in &reply.content {
            if let AssistantContent::Text(text) = block {
                println!("{}", text.text);
            }
        }
        Ok(())
    }
    .await;
    chat.close().await;
    frank_runtime::runtime::setup::print_warnings(&chat.take_warnings());
    result
}

/// Runs `objective` as a goal in print mode: bounded rounds, each ending in the handoff its schema
/// checks. Each round's reply is printed as the chat and the round notices show it, so a long run
/// leaves the transcript its summary and next steps name. A goal that ends on a handoff prints
/// where it ended and why; a failure of the model or the round prompt exits non-zero.
#[allow(clippy::too_many_arguments)]
pub async fn run_goal(
    objective: &str,
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    cancel: &CancellationToken,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<()> {
    let chat = frank_runtime::Chat::new(
        model,
        account,
        trust_override,
        flags,
        None,
        None,
        frank_theme::chat_theme::default_task_look()?,
    )
    .await?;
    let result = async {
        chat.set_lane_spawner(lane_spawner(trust_override, daemon).map_err(anyhow::Error::msg)?);
        let settings = chat.goal_settings();
        let template = chat.goal_prompt()?;
        let mut goal = frank_runtime::goal::Goal::start(
            objective,
            settings.max_rounds,
            settings.max_turns_per_round,
            settings.max_tokens,
        )
        .with_idle_cap(settings.max_idle_rounds);
        chat.record_goal(&goal.entry_record(None))?;
        loop {
            let prompt = goal.round_prompt(&template);
            let round_cancel = cancel.child_token();
            let mut turns = 0;
            let mut cut_by_cap = false;
            let cut = round_cancel.clone();
            let max_turns = goal.max_turns;
            let mut messages = Vec::new();
            goal.begin_round(chat.goal_work_running() > 0);
            let sent = chat
                .send_from(PromptSource::Goal, &prompt, &round_cancel, &mut |event| {
                    print_notes(&event);
                    if let frank_types::AgentEvent::TurnStart = event {
                        turns += 1;
                        if turns >= max_turns {
                            cut_by_cap = true;
                            cut.cancel();
                        }
                    }
                    if let frank_types::AgentEvent::ToolExecutionStart { .. } = &event {
                        goal.note_work();
                    }
                    if let frank_types::AgentEvent::Call { call } = &event {
                        goal.count_tokens(&call.usage);
                    }
                    if let frank_types::AgentEvent::AgentEnd { messages: produced } = &event {
                        messages.extend_from_slice(produced);
                    }
                })
                .await;
            sent?;
            if chat.goal_work_running() > 0 {
                goal.note_work();
            }
            if messages.is_empty() && cancel.is_cancelled() {
                return Ok(());
            }
            if let Some(Message::Assistant(reply)) = messages.last() {
                if !cut_by_cap && let Some(failure) = failure_text(reply) {
                    bail!("goal round {}: {failure}", goal.next_round());
                }
                for block in &reply.content {
                    if let AssistantContent::Text(text) = block {
                        println!("{}", text.text);
                    }
                }
            }
            let reply_text = frank_runtime::goal::round_reply_text(&messages).unwrap_or_default();
            match frank_runtime::goal::parse_handoff(reply_text) {
                Ok(handoff) => {
                    frank_runtime::goal::record_checked(
                        &mut goal,
                        handoff,
                        &settings.done_check,
                        std::time::Duration::from_secs(settings.done_check_timeout_secs),
                        &std::env::current_dir()?,
                    )
                    .await?;
                    chat.record_goal(&goal.entry_record(None))?;
                }
                Err(error) => {
                    goal.stop(frank_runtime::goal::GoalPhase::InvalidHandoff);
                    let reason = if cut_by_cap {
                        format!("the round was cut at its {max_turns}-turn bound ({error})")
                    } else {
                        error.to_string()
                    };
                    chat.record_goal(&goal.entry_record(Some(&reason)))?;
                    bail!("goal round {} had no valid handoff: {reason}", goal.round);
                }
            }
            if !goal.phase.is_active() {
                if let Some(handoff) = &goal.handoff {
                    let outcome = match (&goal.phase, &handoff.blocked) {
                        (frank_runtime::goal::GoalPhase::Blocked, Some(reason)) => reason,
                        _ => &handoff.summary,
                    };
                    println!(
                        "\ngoal {} after {} rounds: {}",
                        goal.phase.name(),
                        goal.round,
                        outcome
                    );
                }
                return Ok(());
            }
        }
    }
    .await;
    chat.close().await;
    frank_runtime::runtime::setup::print_warnings(&chat.take_warnings());
    result
}

/// Builds the runtime chat an outside-placed root chat runs its turns on, in this process. It is
/// built the way `run_goal` builds its own: the session `flags` name (a new session when none is
/// named), the model and trust the chat was given, and the daemon's lane spawner, so `task` and the
/// lane tools still reach the daemon. The chat's thinking level rides in `flags.overrides`.
pub async fn outside_session(
    cwd: &Path,
    model: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<Rc<frank_runtime::Chat>> {
    let chat = frank_runtime::Chat::new_in(
        Some(cwd),
        model,
        None,
        trust_override,
        flags,
        None,
        None,
        frank_theme::chat_theme::default_task_look()?,
    )
    .await?;
    chat.set_lane_spawner(lane_spawner(trust_override, daemon).map_err(anyhow::Error::msg)?);
    Ok(Rc::new(chat))
}

/// Prints on stderr the fixed-context note the chat says, as the warnings print, and the notice of a
/// turn that stopped while the provider still paused it. The print handlers that read other events
/// call it on every event.
fn print_notes(event: &AgentEvent) {
    match event {
        AgentEvent::FixedContextNote { note } => {
            frank_runtime::runtime::setup::print_warnings(std::slice::from_ref(note));
        }
        AgentEvent::MessageEnd { message } => {
            if let Some(notice) = pause_notice(message) {
                eprintln!("frank: {notice}");
            }
            if let Some(verdict) = verdict_notice(message) {
                eprintln!("frank: {verdict}");
            }
        }
        _ => {}
    }
}

/// The text of the second look's last line, when `message` is that line. It is not the answer, so
/// `print_answer` never takes it for the reply.
fn verdict_notice(message: &Message) -> Option<&str> {
    match message {
        Message::Custom(custom) if custom.custom_type == frank_runtime::runtime::RESULT_CHECK_VERDICT_TYPE => {
            match &custom.content {
                UserMessageContent::Text(text) => Some(text),
                UserMessageContent::Blocks(_) => None,
            }
        }
        _ => None,
    }
}

/// The text of the loop's pause-limit notice, when `message` is that notice.
fn pause_notice(message: &Message) -> Option<&str> {
    match message {
        Message::Custom(custom) if custom.custom_type == frank_runtime::runtime::PAUSE_NOTICE_TYPE => {
            match &custom.content {
                UserMessageContent::Text(text) => Some(text),
                UserMessageContent::Blocks(_) => None,
            }
        }
        _ => None,
    }
}

/// Why a reply did not finish, as the text print mode and the chat both show. `None` for a reply
/// that completed. A cut-off reply, a provider error, a cancel and a missing stop reason all count.
pub fn failure_text(reply: &AssistantMessage) -> Option<String> {
    match reply.stop_reason {
        StopReason::Stop | StopReason::ToolUse | StopReason::Refusal | StopReason::Pause => None,
        StopReason::Length => Some(
            "reply cut off at the output limit (maxTokens); raise maxTokens in models.toml"
                .to_owned(),
        ),
        StopReason::Error => Some(
            reply
                .error_message
                .clone()
                .unwrap_or_else(|| "the model request failed".to_owned()),
        ),
        StopReason::Aborted => Some("request aborted".to_owned()),
        StopReason::Pending => Some("the model reply has no stop reason".to_owned()),
    }
}

/// The line a refused turn shows: its `error_message`, else the generic refusal line.
pub fn refusal_text(reply: &AssistantMessage) -> String {
    reply
        .error_message
        .clone()
        .unwrap_or_else(|| frank_types::refusal_line(&reply.model, ""))
}

/// The text stdin holds when it is not a terminal and holds something but whitespace.
pub fn piped_stdin() -> Option<String> {
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// The prompt text and the images one print or chat run sends together.
pub struct Attached {
    pub text: String,
    pub images: Vec<frank_types::ImageContent>,
}

/// The message for one run: the piped text, then one block per `@file` argument, then `message`;
/// parts joined by a blank line. An image goes as an image block, sized and encoded as `read` does;
/// a file with NUL bytes is named with its path, since its bytes are not text; a file that cannot be read
/// is named with its error and the other parts still go; a text file over the
/// `read` cut is cut the way `read` cuts it, with a note; an empty file is named.
pub fn assemble_message(
    message: Option<&str>,
    file_args: &[String],
    stdin: Option<&str>,
    read: &frank_settings::tool_tuning::ReadToolSettings,
    limits: frank_runtime::truncate::ToolLimits,
) -> Result<Attached> {
    let cwd = std::env::current_dir()?;
    let mut parts: Vec<String> = stdin.map(str::to_owned).into_iter().collect();
    let mut images = Vec::new();
    for arg in file_args {
        let path = resolve_read_path(arg, &cwd)?;
        let shown = path.display();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                parts.push(format!("[File {shown} not attached: cannot read: {error}]"));
                continue;
            }
        };
        if bytes.is_empty() {
            parts.push(format!("[Empty file {shown}]"));
        } else if let Some(probe) = frank_runtime::image::probe(&bytes) {
            if bytes.len() > read.max_image_bytes {
                parts.push(format!(
                    "[Image {shown} not attached: {} is over the {} `read.maxImageBytes` limit]",
                    frank_runtime::truncate::format_size(bytes.len()),
                    frank_runtime::truncate::format_size(read.max_image_bytes)
                ));
            } else {
                match frank_runtime::image::attach(
                    &bytes,
                    &probe,
                    read.max_image_dimension,
                    read.max_image_block_bytes,
                    read.jpeg_quality,
                ) {
                    Ok(attached) => {
                        parts.push(format!(
                            "[Image {shown}: {} {}x{}]",
                            attached.mime_type, attached.width, attached.height
                        ));
                        images.push(frank_types::ImageContent {
                            data: attached.data,
                            mime_type: attached.mime_type.to_owned(),
                        });
                    }
                    Err(error) => parts.push(format!("[Image {shown} not attached: {error:#}]")),
                }
            }
        } else if bytes.contains(&0) {
            parts.push(format!(
                "[Binary file {shown}: {} bytes, not text. The read tool can open it.]",
                bytes.len()
            ));
        } else {
            let lossy = String::from_utf8_lossy(&bytes);
            let text = lossy.strip_prefix('\u{feff}').unwrap_or(&lossy);
            let cut = frank_runtime::truncate::truncate_head(text, limits);
            let (content, note) = if cut.first_line_exceeds_limit {
                // No whole line fits, so the start of the first line is shown, cut at a character boundary.
                let first = text.split('\n').next().unwrap_or_default();
                let mut end = limits.max_bytes.min(first.len());
                while !first.is_char_boundary(end) {
                    end -= 1;
                }
                (
                    first[..end].to_owned(),
                    format!(
                        "\n[Showing the first {end} bytes of line 1 ({} limit). The rest is not shown; read the file for it.]",
                        frank_runtime::truncate::format_size(limits.max_bytes)
                    ),
                )
            } else if cut.truncated {
                (
                    cut.content,
                    format!(
                        "\n[Showing lines 1-{} of {} ({} limit). The rest is not shown; read the file for it.]",
                        cut.output_lines,
                        cut.total_lines,
                        frank_runtime::truncate::format_size(limits.max_bytes)
                    ),
                )
            } else {
                (cut.content, String::new())
            };
            parts.push(format!("<file name=\"{shown}\">\n{content}{note}\n</file>"));
        }
    }
    parts.extend(message.filter(|text| !text.is_empty()).map(str::to_owned));
    // Blank-line join, unlike pi's "", keeps piped stdin from running into the message.
    Ok(Attached {
        text: parts.join("\n\n"),
        images,
    })
}

/// A readable file or folder `@path` token in a chat message: the byte range of the token, quotes
/// included, the path as typed, and whether it names a folder with a trailing `/`.
#[derive(Debug, PartialEq, Eq)]
pub struct Mention {
    pub range: std::ops::Range<usize>,
    pub path: String,
    pub folder: bool,
}

/// The `@path` tokens of `message` that name a readable file under `cwd`, or a directory named
/// with a trailing `/`, in text order. These are the tokens a send attaches and the input box
/// paints.
pub fn chat_mentions(message: &str, cwd: &std::path::Path) -> Vec<Mention> {
    let mut found = Vec::new();
    for (index, _) in message.match_indices('@') {
        if index > 0
            && !message[..index]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || "([{<\"'`".contains(c))
        {
            continue;
        }
        let rest = &message[index + 1..];
        let (path, token_len) =
            if let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let body = &rest[quote.len_utf8()..];
                let path = body.find(quote).map(|end| &body[..end]).unwrap_or("");
                (path, quote.len_utf8() * 2 + path.len())
            } else {
                let path = rest
                    .split(|c: char| c.is_whitespace() || c == '@')
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(|c: char| ")]}>.,;:!?\"'`".contains(c));
                (path, path.len())
            };
        if path.is_empty() {
            continue;
        }
        let Ok(resolved) = resolve_read_path(path, cwd) else {
            continue;
        };
        let folder = path.ends_with('/') && resolved.is_dir();
        if resolved.is_file() || folder {
            found.push(Mention {
                range: index..index + 1 + token_len,
                path: path.to_owned(),
                folder,
            });
        }
    }
    found
}

/// The spawner a chat's or print run's `task` tools run children through: the lanes of the lane
/// daemon (`daemon.lanesDir`, else `daemon.dir`), reached through `SocketLanes`. Building it reads
/// the global-only settings, as `frank daemon` does; no daemon starts until a lane is spawned.
pub fn lane_spawner(
    trust_override: Option<bool>,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<Rc<dyn LaneSpawner>, String> {
    let setup = frank_runtime::runtime::setup::Setup::load(trust_override)
        .map_err(|error| format!("{error:#}"))?;
    let settings = setup.global_only.settings.get::<DaemonSettings>().clone();
    let lanes = SocketLanes::from_settings(&setup.global_only.settings, &setup.agent_dir)?;
    Ok(Rc::new(DaemonLanes {
        lanes,
        limits: daemon.limits(&setup.global_only.settings, &setup.agent_dir),
        timeout: Duration::from_millis(settings.start_timeout_ms),
        auto_start: settings.auto_start,
        daemon: Arc::clone(daemon),
    }))
}

/// The daemon's lane spawner. The first spawn starts the daemon when none answers and
/// `daemon.autoStart` is on.
struct DaemonLanes {
    lanes: SocketLanes,
    limits: Limits,
    timeout: Duration,
    auto_start: bool,
    daemon: Arc<dyn DaemonPort>,
}

impl DaemonLanes {
    /// Makes sure a daemon answers on the socket. A connect that succeeds counts as a daemon;
    /// otherwise, with `daemon.autoStart` on, `DaemonPort::start` runs on a thread of its own
    /// with its own runtime, because `LaneSpawner::spawn` is synchronous and a chat may call it
    /// from inside a runtime. With it off no daemon starts and the error names the missing one.
    fn ensure(&self) -> Result<(), String> {
        if std::os::unix::net::UnixStream::connect(self.lanes.socket()).is_ok() {
            return Ok(());
        }
        if !self.auto_start {
            return Err(format!(
                "no daemon answers on {} and `daemon.autoStart` is off: start it with \
                 `frank daemon start`",
                self.lanes.socket().display()
            ));
        }
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| format!("start runtime: {error}"))?
                        .block_on(self.daemon.start(self.lanes.paths(), &self.limits, self.timeout))
                })
                .join()
                .map_err(|_| "daemon start thread panicked".to_owned())?
        })
    }
}

impl LaneSpawner for DaemonLanes {
    fn board(&self) -> Option<Rc<dyn frank_lanes::board::BoardLink>> {
        self.lanes.board()
    }

    fn spawn(&self, request: LaneSpawn) -> Result<SpawnedLane, LaneSpawnError> {
        self.ensure().map_err(LaneSpawnError::Failed)?;
        self.lanes.spawn(request)
    }

    fn write_mark(&self) -> u64 {
        self.lanes.write_mark()
    }

    fn persisted(&self, mark: u64, lanes: &[String]) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        self.lanes.persisted(mark, lanes)
    }

    fn follow<'a>(
        &'a self,
        lane: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<LaneReport, String>> + 'a>> {
        self.lanes.follow(lane)
    }

    fn progress(&self, lane: &str) -> Option<LaneProgress> {
        self.lanes.progress(lane)
    }

    fn running_lanes(&self) -> Vec<RunningLane> { self.lanes.running_lanes() }

    fn running_lane_labels(&self) -> Vec<(String, String)> { self.lanes.running_lane_labels() }

    fn cancel(&self, lane: &str, session: Option<&str>) -> Result<(), String> {
        self.lanes.cancel(lane, session)
    }

    fn send(&self, lane: &str, text: &str) -> Result<(), String> {
        self.lanes.send(lane, text)
    }

    fn amend(&self, lane: &str, heading: &str, text: &str) -> Result<String, String> {
        self.lanes.amend(lane, heading, text)
    }
}
