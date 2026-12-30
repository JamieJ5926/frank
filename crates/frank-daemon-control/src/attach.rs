// Source: cd5a1377ec8:crates/frank-modes/src/attach.rs
//! `frank daemon attach`: one session's transcript, then its live events, on stdout: readable
//! lines by default, raw JSON with `--json`, and one optional message with `--once --message`.
//!
//! Source: old Frank `crates/frank_cli/src/attach_stdin.rs` for the streamed-reader shape that
//! keeps a partially read line from being dropped. The host-tool result protocol that file also
//! carried has no v2 counterpart: a v2 tool runs inside the daemon, so nothing answers it here.

use std::io::{self, BufRead};
use std::thread;

use anyhow::{Result, anyhow};
use frank_rpc::client::{Client, ClientError};
use frank_rpc::commands::{attach, entries::Op, prompt, steer};
use frank_rpc::jsonl::write_record;
use frank_rpc::port::CompactionFailed;
use frank_rpc::protocol::{LiveState, ServerMsg, SessionSnapshot};
use frank_rpc::transport::Transport;
use frank_types::{
    AgentEvent, AssistantContent, AssistantMessage, Message, UserContent, UserMessageContent,
};
use tokio::sync::mpsc;

use crate::daemon_out;
use crate::session_ctl;

/// `frank daemon attach ID`: bind the session, print its history, then follow the session until
/// stdin ends or the daemon closes the connection. By default the history and the live events
/// print as readable `user:`/`assistant:`/`tool:` lines; with `json` every line is raw JSON (one
/// `{"type":"message"}` line per history message, one record per live event), byte-for-byte the
/// old shape. `message` sends exactly one prompt (idle) or steer (a turn running, per the attach
/// snapshot) on this same bound connection, before following begins; `once` then exits when the
/// following turn ends, or right after the history when nothing was sent and no turn runs.
pub async fn run(
    trust_override: Option<bool>,
    session: &str,
    json: bool,
    once: bool,
    message: Option<&str>,
    endpoint: Option<&str>,
) -> Result<()> {
    let daemon = session_ctl::daemon(trust_override)?;
    match endpoint {
        None => follow(daemon.client().await?, session, json, once, message).await,
        Some(endpoint) => {
            follow(daemon.tcp_client(endpoint).await?, session, json, once, message).await
        }
    }
}

/// Binds `session` on `client` and follows it: the history, an optional single message sent on
/// this connection, then the live events. Without `once` it follows until stdin ends or the
/// daemon closes the connection; with `once` it exits when the turn this call sent (or found
/// running) ends, or at once after the history when there is nothing to wait for; a connection
/// closed before that end is an error. `run` gives it a Unix or a TCP client.
async fn follow<T: Transport + 'static>(
    mut client: Client<T>,
    session: &str,
    json: bool,
    once: bool,
    message: Option<&str>,
) -> Result<()> {
    let snapshot = client.attach(session, None).await?;
    let running_at_attach = running(&snapshot);
    if snapshot.window.first_index > 0 {
        let notice = format!("{} earlier entries not loaded", snapshot.window.first_index);
        let written = if json {
            session_ctl::json_line(&serde_json::json!({"type": "notice", "text": notice}))
        } else {
            daemon_out::line(&notice)
        };
        if let Err(error) = written {
            return stdout_closed(error);
        }
    }
    for message in &snapshot.messages {
        let written = if json {
            session_ctl::json_line(&history_json(message))
        } else {
            write_history_readable(message)
        };
        if let Err(error) = written {
            return stdout_closed(error);
        }
    }
    if !json {
        if let Some(partial) = &snapshot.partial {
            if let Err(error) = write_assistant_readable(partial) {
                return stdout_closed(error);
            }
        }
        if let Err(error) = write_running_readable(&snapshot) {
            return stdout_closed(error);
        }
    }
    // Exactly one message, on this bound connection, before the reader task owns the transport:
    // `client.send` writes the op and reads nothing, so no live event is consumed here (the
    // `prompt_observed`/`steer` helpers read replies and would drop the pushes this follow is
    // here to print, and a second connection would double-deliver beside this one). A prompt
    // while a turn runs is queued as a follow-up by the daemon (`busy_prompt`), so the steer op
    // only names the queue the text lands on: the same outcome either way.
    let mut sent_id: Option<u64> = None;
    if let Some(text) = message {
        if running_at_attach {
            sent_id = Some(client.send(Op::Steer(steer::Steer {
                session: None,
                text: text.to_owned(),
                client_id: None,
            })).await?);
        } else {
            sent_id = Some(client.send(Op::Prompt(prompt::Prompt {
                text: text.to_owned(),
                client_id: None,
            })).await?);
        }
    }
    if once && message.is_none() && !running_at_attach {
        return Ok(());
    }
    let wait_for_turn_end = once && (message.is_some() || running_at_attach);
    let id = snapshot.id.clone();
    // The reader owns the transport on a task of its own: a line read inside the select below
    // cannot be cancelled halfway and lose the bytes it had already consumed.
    let (tx, mut messages) = mpsc::unbounded_channel::<Result<Option<ServerMsg>, ClientError>>();
    tokio::spawn(async move {
        let mut reattach_id: Option<u64> = None;
        loop {
            let forward = match client.next_msg().await {
                // A refused re-attach: the turn's end can no longer be learned, so the follow fails.
                Ok(Some(ServerMsg::Error {
                    id: Some(reply_id),
                    code,
                    message,
                })) if reattach_id == Some(reply_id) => {
                    let _ = tx.send(Err(ClientError::Daemon { code, message }));
                    false
                }
                Ok(Some(message)) => {
                    // A `Resync` means dropped events, possibly the `TurnEnded` this follow waits
                    // for: attach again for a fresh snapshot. `send`, not `client.attach`, which
                    // would skip a `TurnEnded` pushed ahead of its reply.
                    let asked = match &message {
                        ServerMsg::Resync { .. } if wait_for_turn_end => client
                            .send(Op::Attach(attach::Attach {
                                session: id.clone(), interactive: false, print: false,
                                build: None,
                                max_bytes: None,
                            }))
                            .await
                            .map(|request| reattach_id = Some(request)),
                        _ => Ok(()),
                    };
                    match asked {
                        Ok(()) => tx.send(Ok(Some(message))).is_ok(),
                        Err(error) => {
                            // The `Resync` goes ahead of the error so its `missed` is counted.
                            let _ = tx.send(Ok(Some(message)));
                            let _ = tx.send(Err(error));
                            false
                        }
                    }
                }
                Ok(None) => {
                    let _ = tx.send(Ok(None));
                    false
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                    false
                }
            };
            if !forward {
                break;
            }
        }
    });
    let (done, mut stdin_done) = mpsc::unbounded_channel();
    if !once {
        spawn_stdin_reader(done);
    }
    let mut dropped = 0;
    // Every ending of the follow is a `return` inside this block, so it has one exit.
    let ended: Result<()> = async {
        loop {
            tokio::select! {
                _ = stdin_done.recv(), if !once => return Ok(()),
                message = messages.recv() => match message {
                    None | Some(Ok(None)) => {
                        if wait_for_turn_end {
                            return Err(anyhow!("the daemon closed the connection before the turn ended"));
                        }
                        return Ok(());
                    }
                    Some(Ok(Some(ServerMsg::Event { event }))) => {
                        let written = if json {
                            write_record(&mut io::stdout(), &event)
                        } else {
                            write_event_readable(&event)
                        };
                        if let Err(error) = written {
                            return stdout_closed(error);
                        }
                    }
                    Some(Ok(Some(ServerMsg::TurnEnded { error: Some(error), .. }))) if wait_for_turn_end => {
                        let notice = CompactionFailed::from_error_text(&error).is_some();
                        let written = if notice && json { session_ctl::json_line(&serde_json::json!({"type": "notice", "text": error})) } else if notice { daemon_out::line(format_args!("notice: {error}")) } else if !json { daemon_out::line(format_args!("error: {error}")) } else { Ok(()) };
                        if let Err(write_error) = written { return stdout_closed(write_error); }
                        if notice { return Ok(()); }
                        return Err(anyhow!(error));
                    }
                    Some(Ok(Some(ServerMsg::TurnEnded { .. }))) if wait_for_turn_end => {
                        return Ok(());
                    }
                    Some(Ok(Some(ServerMsg::Resync { missed }))) if wait_for_turn_end => {
                        dropped += missed;
                    }
                    // The reply to the reader's re-attach: a turn still running is followed on.
                    Some(Ok(Some(ServerMsg::Attached { session: fresh, .. })))
                        if wait_for_turn_end && !running(&fresh) =>
                    {
                        return Ok(());
                    }
                    Some(Ok(Some(
                        message @ (ServerMsg::Ask { .. } | ServerMsg::AskClosed { .. }),
                    ))) => {
                        let written = if json {
                            write_record(&mut io::stdout(), &message)
                        } else if let ServerMsg::Ask { questions, .. } = &message {
                            write_lines(ask_lines(questions))
                        } else {
                            Ok(())
                        };
                        if let Err(error) = written {
                            return stdout_closed(error);
                        }
                    }
                    Some(Ok(Some(ServerMsg::Error {
                        id: Some(reply_id),
                        message,
                        ..
                    }))) => {
                        // A refusal of the one op this attach sent: `--once` must not wait for a
                        // turn that will never start (a refused Prompt), nor report success for a
                        // steer that was dropped. In `--json` mode no line is added to stdout, so
                        // scripted consumers keep the old bytes; the refusal still exits nonzero.
                        if wait_for_turn_end && sent_id == Some(reply_id) {
                            return Err(anyhow!(message));
                        }
                        if !json {
                            if let Err(error) =
                                daemon_out::line(format_args!("error: {message}"))
                            {
                                return stdout_closed(error);
                            }
                        }
                    }
                    Some(Ok(Some(ServerMsg::Error { id: None, message, .. }))) => {
                        return Err(anyhow!(message));
                    }
                    Some(Ok(Some(_))) => {}
                    Some(Err(error)) => return Err(error.into()),
                }
            }
        }
    }
    .await;
    // After the loop so that every ending reports what was dropped, not only the re-attach one.
    if dropped > 0 {
        daemon_out::error_line(format_args!(
            "frank: this attach fell behind and {dropped} events were dropped; run `frank daemon attach {}` again to read the history",
            snapshot.id
        ));
    }
    ended
}

/// A turn or a run holds the session.
fn running(snapshot: &SessionSnapshot) -> bool {
    snapshot.status.turn.is_some() || snapshot.status.state != LiveState::Idle
}

/// The readable history for one message: the `message_line` the shared transcript prints, plus
/// the tool lines it leaves out. An assistant's tool calls follow its text line, one
/// `tool: <name> <args-compact>` per call; a tool result prints `tool: <name> done|error ...`.
/// `message_line` itself is untouched: `daemon send` shares it and keeps its shape.
fn write_history_readable(message: &Message) -> io::Result<()> {
    if let Message::Assistant(reply) = message {
        let text = reply_text(reply);
        if !text.is_empty() {
            daemon_out::line(format_args!("assistant: {text}"))?;
        }
        return write_tool_calls(reply);
    }
    if let Message::ToolResult(result) = message {
        let state = if result.is_error { "error" } else { "done" };
        let text = result_text(result);
        return if text.is_empty() {
            daemon_out::line(format_args!("tool: {} {state}", result.tool_name))
        } else {
            daemon_out::line(format_args!("tool: {} {state} {text}", result.tool_name))
        };
    }
    match message_line(message) {
        Some((role, text)) => daemon_out::line(format_args!("{role}: {text}")),
        None => Ok(()),
    }
}

/// The live form of a finished message: its text, without the tool lines. A live turn prints
/// each tool already via `ToolExecutionStart`/`ToolExecutionEnd`, so re-printing them here
/// (history's only record, there being no tool events in a snapshot) would show every tool
/// twice. A tool result has no live line of its own beyond that pair, so it prints nothing.
fn write_live_message_readable(message: &Message) -> io::Result<()> {
    if let Message::Assistant(reply) = message {
        let text = reply_text(reply);
        return if text.is_empty() {
            Ok(())
        } else {
            daemon_out::line(format_args!("assistant: {text}"))
        };
    }
    if matches!(message, Message::ToolResult(_)) {
        return Ok(());
    }
    match message_line(message) {
        Some((role, text)) => daemon_out::line(format_args!("{role}: {text}")),
        None => Ok(()),
    }
}

/// One `tool: <name> <args-compact>` line per tool call in `reply`, args as the compact JSON
/// object `sessions show --steps` prints.
fn write_tool_calls(reply: &AssistantMessage) -> io::Result<()> {
    for block in &reply.content {
        if let AssistantContent::ToolCall(call) = block {
            let args = serde_json::Value::Object(call.arguments.clone());
            daemon_out::line(format_args!("tool: {} {args}", call.name))?;
        }
    }
    Ok(())
}

/// The in-flight reply the snapshot carries: its text and its tool calls, as readable lines.
fn write_assistant_readable(reply: &AssistantMessage) -> io::Result<()> {
    let text = reply_text(reply);
    if !text.is_empty() {
        daemon_out::line(format_args!("assistant: {text}"))?;
    }
    write_tool_calls(reply)
}

/// The snapshot's running state, so a stuck session's in-flight turn is visible before the live
/// events take over: `running turn <id>` while a turn runs, else its state word.
fn write_running_readable(snapshot: &SessionSnapshot) -> io::Result<()> {
    match (&snapshot.status.turn, snapshot.status.state) {
        (Some(turn), _) => daemon_out::line(format_args!("running turn {turn}")),
        (None, LiveState::Idle) => Ok(()),
        (None, state) => daemon_out::line(format_args!("running {state:?}")),
    }
}

fn result_text(result: &frank_types::ToolResultMessage) -> String {
    // The result's text blocks, concatenated as they stand.
    result
        .content
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(part) => Some(part.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect()
}

/// The live events in readable form. Only `MessageEnd`, `ToolExecutionStart` and
/// `ToolExecutionEnd` print; deltas, thinking, cache and start/end bookkeeping would duplicate
/// what the end of a message and a tool call already said, so they are suppressed. A live
/// `MessageEnd` prints text only: its tool calls and results were already printed (once) by
/// the `ToolExecutionStart`/`ToolExecutionEnd` pair, unlike history, which has no tool events.
fn write_event_readable(event: &AgentEvent) -> io::Result<()> {
    match event {
        AgentEvent::MessageEnd { message } => write_live_message_readable(message),
        AgentEvent::ToolExecutionStart { tool_name, args, .. } => {
            let args = serde_json::Value::Object(args.clone());
            daemon_out::line(format_args!("tool: {tool_name} {args}"))
        }
        AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            duration_ms,
            ..
        } => {
            let state = if result.is_error { "error" } else { "done" };
            let took = duration_ms
                .map(|ms| format!(" ({ms}ms)"))
                .unwrap_or_default();
            daemon_out::line(format_args!("tool: {tool_name} {state}{took}"))
        }
        _ => Ok(()),
    }
}

/// One `ask:` line per question an ask put to the session, with its options named.
fn ask_lines(questions: &[frank_types::Question]) -> Vec<String> {
    if questions.is_empty() {
        return vec!["ask:".to_owned()];
    }
    questions
        .iter()
        .map(|question| {
            let options: Vec<&str> = question
                .options
                .iter()
                .map(|option| option.label.as_str())
                .collect();
            if options.is_empty() {
                format!("ask: {}", question.question)
            } else {
                format!("ask: {} [{}]", question.question, options.join(", "))
            }
        })
        .collect()
}

fn write_lines(lines: Vec<String>) -> io::Result<()> {
    for line in lines {
        daemon_out::line(line)?;
    }
    Ok(())
}

/// A reader that closed the pipe ends the follow cleanly; any other write error is the result.
fn stdout_closed(error: io::Error) -> Result<()> {
    daemon_out::settle(Err(error)).map_err(|error| anyhow!("write stdout: {error}"))
}

/// Stdin carries no command in this mode, so its end is how a follower leaves: a terminal closing
/// its input, or stdin already at end of file.
fn spawn_stdin_reader(done: mpsc::UnboundedSender<()>) {
    thread::spawn(move || {
        let mut lines = io::stdin().lock().lines();
        while lines.next().is_some_and(|line| line.is_ok()) {}
        let _ = done.send(());
    });
}

/// The transcript line for one message, shared with `daemon send`. The system prompt, a tool
/// result and a custom message with `display` off carry no text a follower reads here, so they
/// print nothing; attach's readable view adds its own tool lines beside it.
pub fn message_line(message: &Message) -> Option<(&'static str, String)> {
    match message {
        Message::User(user) => Some(("user", user_text(&user.content))),
        Message::Custom(custom) => custom.display.then(|| {
            let text = custom
                .advisor_body()
                .or_else(|| frank_tools_lanes::tools::task::card::round_line(custom))
                .map_or_else(|| user_text(&custom.content), str::to_owned);
            let rule = frank_tools_lanes::tools::task::card::rule_interrupt(&text)
                .filter(|_| custom.custom_type == frank_types::RULE_INTERRUPT_TYPE);
            match rule {
                Some(interrupt) => ("notice", interrupt.head),
                None => (
                    "notice",
                    frank_tools_lanes::tools::task::card::notice_body(&text).to_owned(),
                ),
            }
        }),
        Message::Assistant(reply) => Some(("assistant", reply_text(reply))),
        Message::System(_) | Message::ToolResult(_) => None,
    }
}

/// The `--json` line for one history message: the message as the daemon holds it, whatever its
/// role, so a consumer sees the system prompt and tool results that `message_line` drops.
pub fn history_json(message: &Message) -> serde_json::Value {
    serde_json::json!({"type": "message", "message": message})
}

fn user_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                UserContent::Text(part) => Some(part.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect(),
    }
}

fn reply_text(reply: &AssistantMessage) -> String {
    reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(part) => Some(part.text.as_str()),
            AssistantContent::Thinking(_) | AssistantContent::ToolCall(_) => None,
        })
        .collect()
}

