//! The turn-end language-server check: the errors a running server reports in the files an
//! interactive chat turn changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use frank_agent::hooks::{Hooks, StopHooks, StopVerdict, StopView};
use frank_lsp::lsp::{LspService, Problem};
use frank_lsp::tool::StopOnDrop;
use frank_settings::lsp::LspSettings;
use frank_tool_trait::types::BoxFuture;
use frank_tools::snapshot::SnapshotStore;
use frank_types::{
    AssistantContent, CustomMessage, Message, StopReason, UserMessageContent, now_ms,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::setup::Setup;

/// The `custom_type` of the message; one in the prompt's cycle means it was already sent.
const LSP_ERRORS_TYPE: &str = "lsp-errors";

/// Empty for a lane or print run, when `lsp.turnEndNotes` or `lsp.turnEndWaitMs` is 0, and with no
/// language server configured.
pub(super) fn hooks(setup: &Setup, interactive: bool) -> Hooks {
    let lsp = setup.loaded.settings.get::<LspSettings>();
    if !interactive
        || lsp.turn_end_notes == 0
        || lsp.turn_end_wait_ms == 0
        || lsp.servers.is_empty()
    {
        return Hooks::default();
    }
    let loaded = frank_loader::brief::shipped_text(&setup.agent_dir, setup.seed(), "lsp_notes.md")
        .map_err(anyhow::Error::from)
        .and_then(|text| Ok((text, LspService::new(&setup.cwd, lsp)?)));
    let (text, service) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!(
                "frank: warning: the language-server errors could not be set up, so the turn-end language-server check is off: {error}"
            );
            return Hooks::default();
        }
    };
    Hooks {
        stop: Arc::from([Arc::new(LspNotes {
            text,
            service: Arc::new(service),
            cwd: setup.cwd.clone(),
            max: lsp.turn_end_notes,
            wait: Duration::from_millis(lsp.turn_end_wait_ms),
        }) as Arc<dyn StopHooks>]),
        ..Hooks::default()
    }
}

/// Sends the new errors in the files the prompt's cycle changed, at most once per prompt.
struct LspNotes {
    text: String,
    service: Arc<LspService>,
    cwd: PathBuf,
    max: usize,
    wait: Duration,
}

/// The files the successful `edit` and `write` calls in `messages` changed, in first-change order,
/// each with the tag of its text before that first change when an `edit` result carries it.
fn changed_files(messages: &[Message], cwd: &Path) -> Vec<(PathBuf, Option<String>)> {
    let mut calls = HashMap::new();
    let mut files: Vec<(PathBuf, Option<String>)> = Vec::new();
    for message in messages {
        match message {
            Message::Assistant(reply) => {
                for content in &reply.content {
                    if let AssistantContent::ToolCall(call) = content {
                        calls.insert(call.id.as_str(), call);
                    }
                }
            }
            Message::ToolResult(result) if !result.is_error => {
                let Some(call) = calls.get(result.tool_call_id.as_str()) else {
                    continue;
                };
                if call.name != "edit" && call.name != "write" {
                    continue;
                }
                for path in frank_archive::claim_check::written_paths(&call.name, &call.arguments) {
                    let Ok(path) = frank_fs::path_utils::resolve_to_cwd(&path, cwd) else {
                        continue;
                    };
                    if files.iter().any(|(seen, _)| *seen == path) {
                        continue;
                    }
                    let tag = result
                        .details
                        .as_ref()
                        .filter(|_| call.name == "edit")
                        .and_then(|details| details.get("snapshot"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    files.push((path, tag));
                }
            }
            _ => {}
        }
    }
    files
}

/// `errors` less the `old` ones, each old error cancelling one: first by line and message, then by
/// message alone, because an edit shifts lines.
fn subtract(mut errors: Vec<Problem>, old: &[Problem]) -> Vec<Problem> {
    let mut old: Vec<&Problem> = old.iter().collect();
    errors.retain(|error| {
        !take(&mut old, |old| {
            old.line == error.line && old.message == error.message
        })
    });
    errors.retain(|error| !take(&mut old, |old| old.message == error.message));
    errors
}

fn take(old: &mut Vec<&Problem>, same: impl Fn(&Problem) -> bool) -> bool {
    old.iter()
        .position(|problem| same(problem))
        .map(|at| old.swap_remove(at))
        .is_some()
}

/// One line per new error in `files`, at most `max`, waiting no later than `until` for them all.
fn error_lines(
    service: &LspService,
    files: &[(PathBuf, Option<String>)],
    max: usize,
    until: Instant,
    stop: &AtomicBool,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (path, tag) in files {
        let Some(file) = service.running_errors(&path.to_string_lossy(), until, stop) else {
            continue;
        };
        // Without the server's answer for the pre-edit text, what was there before is not known.
        let errors = match (&file.before, tag) {
            (Some((text, old)), Some(tag)) if *tag == SnapshotStore::tag_of(text) => {
                subtract(file.errors, old)
            }
            _ => file.errors,
        };
        lines.extend(errors.iter().take(max - lines.len()).map(|error| {
            let message = error
                .message
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            format!("- {}:{}:{}: {message}", file.path, error.line, error.column)
        }));
        if lines.len() >= max {
            break;
        }
    }
    lines
}

impl StopHooks for LspNotes {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            // A print client can prompt a chat whose hooks were built for an interactive run.
            if end.reason != StopReason::Stop
                || super::PRINT_PROMPT
                    .try_with(|print| *print)
                    .unwrap_or(false)
            {
                return StopVerdict::Stop;
            }
            let messages = &end.messages[end.prompt_start..];
            if messages.iter().any(|message| {
                matches!(message, Message::Custom(custom) if custom.custom_type == LSP_ERRORS_TYPE)
            }) {
                return StopVerdict::Stop;
            }
            let files = changed_files(messages, &self.cwd);
            if files.is_empty() {
                return StopVerdict::Stop;
            }
            let until = Instant::now() + self.wait;
            let stop = Arc::new(AtomicBool::new(false));
            // Esc drops this future, which stops the worker.
            let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
            let service = Arc::clone(&self.service);
            let max = self.max;
            let worker = tokio::task::spawn_blocking(move || {
                error_lines(&service, &files, max, until, &stop)
            });
            let lines = match worker.await {
                Ok(lines) if !lines.is_empty() => lines,
                _ => return StopVerdict::Stop,
            };
            let text = self.text.trim().replace("{errors}", &lines.join("\n"));
            StopVerdict::Continue(vec![Message::Custom(CustomMessage {
                custom_type: LSP_ERRORS_TYPE.to_owned(),
                content: UserMessageContent::Text(text),
                display: true,
                details: None,
                timestamp: now_ms(),
            })])
        })
    }
}
