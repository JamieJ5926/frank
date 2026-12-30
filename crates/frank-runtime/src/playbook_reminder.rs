//! The stop-time playbook check. When a turn's final reply has a `Playbook: <file>.md` line
//! and that playbook is not in the model's context, the model gets one reminder as its next message
//! and the run goes on, so the playbook's steps are read before the work carries on.
//!
//! The reply's text is read through `todo_reminder::awaiting`. The playbook is the file `read` gives
//! for `playbooks/<file>`, and it is in context when tool results, from this turn or an earlier one,
//! still show every line it has now. A `read` result counts when its call opens that very file; a
//! `read` path resolves as `read` resolves it: a `skill://` address, the run's `playbooks/<file>.md`,
//! else a path from the session's folder. A shell command can write a path in too many ways to
//! resolve, so a `bash` result counts by the lines it shows, when its command names the file or its
//! output holds the file's first line.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::UNIX_EPOCH;

use frank_agent::hooks::{Hooks, StopHooks, StopVerdict, StopView};
use frank_config::text::fill;
use frank_fs::path_utils::{resolve_read_path, split_selector};
use frank_loader::playbook::PlaybookFile;
use frank_loader::skills::Skill;
use frank_tool_trait::types::BoxFuture;
use frank_types::{
    AssistantContent, CustomMessage, Message, StopReason, ToolResultMessage, UserContent,
    UserMessageContent, now_ms,
};
use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::local_addr::{playbook_path, skill_path};
use crate::prompt::{PromptTexts, Text};
use crate::todo_reminder::awaiting;

/// The `custom_type` of a reminder message; the gate counts these in the cycle.
const REMINDER_TYPE: &str = "playbook-reminder";

static PLAYBOOK_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*Playbook:\s*([\w.-]+\.md)\b").expect("playbook line regex")
});

/// Reads the run's playbooks from disk, as a build of the `read` tool does.
type LoadPlaybooks = Box<dyn Fn() -> Arc<[PlaybookFile]> + Send + Sync>;

/// The stop hook that sends the reminder. `cwd`, `skills` and the playbooks are what the run's `read`
/// resolves a path against.
struct PlaybookReminder {
    template: String,
    cwd: PathBuf,
    skills: Arc<[Skill]>,
    factory: bool,
    research_online: bool,
    /// The list at this hook's build, which the `read` tool built beside it holds.
    built: Arc<[PlaybookFile]>,
    /// A model switch rebuilds `read` and keeps the hook, so the list on disk now counts too.
    load: LoadPlaybooks,
}

/// The stop hooks for the main agent's turn.
pub fn hooks(
    texts: &PromptTexts,
    cwd: &Path,
    skills: &Arc<[Skill]>,
    factory: bool,
    research_online: bool,
    load: impl Fn() -> Arc<[PlaybookFile]> + Send + Sync + 'static,
) -> Hooks {
    let reminder = PlaybookReminder {
        template: texts.get(Text::PlaybookStopReminder).to_owned(),
        cwd: cwd.to_path_buf(),
        skills: Arc::clone(skills),
        factory,
        research_online,
        built: load(),
        load: Box::new(load),
    };
    Hooks {
        stop: Arc::from([Arc::new(reminder) as Arc<dyn StopHooks>]),
        ..Hooks::default()
    }
}

impl PlaybookReminder {
    /// The gates in order; each returns `Stop` when it fails, and the reminder otherwise.
    fn verdict(&self, end: &StopView<'_>) -> StopVerdict {
        // G1: only the normal stop. An error, an abort, a refusal, or a tool-use stop gets no reminder.
        if end.reason != StopReason::Stop {
            return StopVerdict::Stop;
        }
        // G2: the reply's last `Playbook:` line names the file the context must hold. The model
        // declares its playbook at the end, so an earlier quoted line does not decide the check.
        let last_reply = end.messages.iter().rev().find_map(|message| match message {
            Message::Assistant(reply) => Some(reply),
            _ => None,
        });
        let Some(reply) = last_reply else {
            return StopVerdict::Stop;
        };
        let text = awaiting::assistant_text(reply);
        let Some(captures) = PLAYBOOK_LINE.captures_iter(&text).last() else {
            return StopVerdict::Stop;
        };
        let file = &captures[1];
        // G3: one reminder per prompt. A reply that ignores the reminder must end the turn, not loop.
        // The loop adds its own user messages inside a prompt, so the last user message is not where
        // the prompt starts.
        if end.messages[end.prompt_start..].iter().any(is_reminder) {
            return StopVerdict::Stop;
        }
        // G4: the context still shows the playbook. A compaction or a prune that removed or cut the
        // results brings the reminder back.
        if self.playbook_in_context(end.messages, file, self.research_online) {
            return StopVerdict::Stop;
        }
        // G5: the reminder names the reply's file, and the address whose `read` counts, spelled as
        // the listed playbook is: `read` matches that name by case.
        let folded = file.to_lowercase();
        let load = (self.load)();
        let name = listed(&self.built, &folded)
            .or_else(|| listed(&load, &folded))
            .map_or_else(
                || file.to_owned(),
                |playbook| format!("{}.md", playbook.name()),
            );
        let text = fill(self.template.trim_end(), &[("file", file), ("name", &name)]);
        StopVerdict::Continue(vec![Message::Custom(CustomMessage {
            custom_type: REMINDER_TYPE.to_owned(),
            content: UserMessageContent::Text(text),
            display: true,
            details: Some(serde_json::json!({"origin": "frank-harness", "customType": REMINDER_TYPE})),
            timestamp: now_ms(),
        })])
    }

    /// True when the tool results in `messages` still show every line of the playbook `file` as `read`
    /// renders it.
    ///
    /// Compaction removes a result and pruning cuts it, so either leaves lines unshown. A result
    /// older than the file's last change shows nothing.
    fn playbook_in_context(&self, messages: &[Message], file: &str, research_online: bool) -> bool {
        self.shown_by(&self.built, messages, file, research_online)
            || self.shown_by(&(self.load)(), messages, file, research_online)
    }

    /// `playbook_in_context` for a `read` that holds `playbooks`.
    fn shown_by(
        &self,
        playbooks: &[PlaybookFile],
        messages: &[Message],
        file: &str,
        research_online: bool,
    ) -> bool {
        // The playbook name may hold non-ASCII letters (`\w` is Unicode), so the fold is Unicode too.
        let folded = file.to_lowercase();
        // The file `read` gives for `playbooks/<file>`: the listed one, else the session folder's.
        let listed = listed(playbooks, &folded).map(|playbook| playbook.path().to_path_buf());
        let Some(playbook) =
            listed.or_else(|| resolve_read_path(&format!("playbooks/{file}"), &self.cwd).ok())
        else {
            return false;
        };
        let Some(id) = file_id(&playbook) else {
            return false;
        };
        // The calls whose result may show the file, and whether the call itself names it.
        let mut open = HashMap::new();
        let mut results = Vec::new();
        for message in messages {
            match message {
                Message::Assistant(reply) => {
                    for block in &reply.content {
                        let AssistantContent::ToolCall(call) = block else {
                            continue;
                        };
                        let argument =
                            |name: &str| call.arguments.get(name).and_then(Value::as_str);
                        let named = match call.name.as_str() {
                            "read" => argument("path")
                                .is_some_and(|paths| self.read_opens(playbooks, paths, &folded, id))
                                .then_some(true),
                            "bash" => argument("command")
                                .map(|command| command.to_lowercase().contains(&folded)),
                            _ => None,
                        };
                        // Providers reuse call ids, so a later call takes the id over.
                        match named {
                            Some(named) => open.insert(call.id.as_str(), named),
                            None => open.remove(call.id.as_str()),
                        };
                    }
                }
                Message::ToolResult(result) => {
                    if let Some(named) = open.remove(result.tool_call_id.as_str())
                        && !result.is_error
                    {
                        results.push((result, named));
                    }
                }
                _ => {}
            }
        }
        shows_whole_file(&playbook, self.factory, research_online, &results)
    }

    /// True when a `read` of `paths` opens the file `id` by the name `folded`. The read tool takes
    /// several paths in one call, split on `;` or on spaces. A name with a space looks the same
    /// without the disk, so every part counts. The name compares without case, since the disk may be
    /// case-insensitive (`Feature.md` is `feature.md`).
    fn read_opens(
        &self,
        playbooks: &[PlaybookFile],
        paths: &str,
        folded: &str,
        id: (u64, u64),
    ) -> bool {
        paths
            .split(|c: char| c == ';' || c.is_whitespace())
            .filter_map(|path| {
                // The read tool strips the outer double quotes and one leading `@`. A quoted name
                // with a space arrives as two tokens, each with one quote at its end, so trim every
                // quote.
                let path = path.trim_matches('"');
                let path = path.strip_prefix('@').unwrap_or(path);
                let (base, selector) = split_selector(path).ok()?;
                if base.rsplit('/').next()?.to_lowercase() != folded {
                    return None;
                }
                let raw = selector.is_some_and(|selector| selector.raw);
                self.read_target(playbooks, &base, raw)
            })
            .any(|path| file_id(&path) == Some(id))
    }

    /// The file a `read` of `path` opens, by the resolvers `read` itself uses. A raw read skips the
    /// run's playbooks.
    fn read_target(&self, playbooks: &[PlaybookFile], path: &str, raw: bool) -> Option<PathBuf> {
        if let Some(rest) = path.strip_prefix("skill://") {
            return skill_path(&self.skills, rest).ok();
        }
        (!raw)
            .then(|| playbook_path(playbooks, path))
            .flatten()
            .or_else(|| resolve_read_path(path, &self.cwd).ok())
    }
}

/// The playbook of `playbooks` whose file name, in lower case, is `folded`.
fn listed<'a>(playbooks: &'a [PlaybookFile], folded: &str) -> Option<&'a PlaybookFile> {
    playbooks
        .iter()
        .find(|playbook| format!("{}.md", playbook.name()).to_lowercase() == folded)
}

fn is_reminder(message: &Message) -> bool {
    matches!(message, Message::Custom(custom) if custom.custom_type == REMINDER_TYPE)
}

/// The file `path` opens, whatever the spelling, a symlink or a disk that ignores case.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

/// True when `results` show every line of the file at `path` rendered as `read` renders it, its
/// frontmatter and blank lines aside. A result whose call does not name the file counts only when it
/// holds the file's first line, a test cheap enough for every long command output. A path that names
/// no file on disk proves nothing.
fn shows_whole_file(
    path: &Path,
    factory: bool,
    research_online: bool,
    results: &[(&ToolResultMessage, bool)],
) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return false;
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let body = frank_loader::template::render_playbook(&raw, factory, research_online);
    let modified = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let steps = body
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---"))
        .map_or(body.as_str(), |(_, after)| after);
    let mut lines = steps
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    let first = lines.peek().copied().unwrap_or_default();
    let mut shown = HashSet::new();
    // The kept prefixes of the lines a width limit cut.
    let mut cut = Vec::new();
    for (result, named) in results {
        if result.timestamp < modified {
            continue;
        }
        for block in &result.content {
            let UserContent::Text(text) = block else {
                continue;
            };
            if !named && !text.text.contains(first) {
                continue;
            }
            for line in text.text.lines() {
                shown.insert(line);
                if let Some(prefix) = line.strip_suffix('…').filter(|prefix| !prefix.is_empty()) {
                    cut.push(prefix);
                }
            }
        }
    }
    lines.all(|line| shown.contains(line) || cut.iter().any(|prefix| line.starts_with(prefix)))
}

impl StopHooks for PlaybookReminder {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move { self.verdict(end) })
    }
}
