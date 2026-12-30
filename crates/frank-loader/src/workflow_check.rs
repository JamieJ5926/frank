//! The workflow check: whether a lane ran the playbook its brief named. The lane's saved
//! session gives the first user message, which names the playbook after a `playbook:` label, the tool
//! calls the lane made, and its last assistant text, which is its final report. The check reports
//! the playbook read, each numbered step copied into a todo call, a read of each `principle-*`
//! skill the playbook names, and each `principle-*` leaf a `Principles` section of the report
//! claims that no read call opened.
//! The playbook counts as read when the first user message carried its whole text, or a read or
//! bash result showed it. A brief that only names the playbook, or carries part of it, earns
//! nothing.
//! The step-copy requirement applies only to a seat the harness gives a `todo` tool; the caller decides
//! that with `frank_coding::tools::task::seat_has_todo`. The playbook and principle reads apply to every
//! seat.
//! The review requirement (the `review:` line) is a pure rule over the paths a lane's own commits
//! change; its caller gathers them from git and the daemon.
//! Source: the planning vault's playbook and principle checkers, which are not in this repository,
//! landed as `frank lane check`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::bail;
use frank_types::WorkflowVerdict;
use serde::Deserialize;
use serde_json::Value;

mod credit;
mod review;
mod snapshot_tag;

pub use review::{Review, ReviewSubject, review, review_of_head};

use crate::brief::{playbook_source, playbook_stem};
use crate::playbook::PlaybookFile;
use crate::template::{render_playbook, research_online};
use crate::skills::Skill;

/// Leading words a step must share with a todo call to count as copied. The CLI `--words` default and the daemon verdict both use it.
pub const DEFAULT_WORDS: usize = 6;

const READ_TOOL: &str = "read";
const TOUCH_TOOLS: [&str; 2] = ["edit", "write"];
const TODO_TOOL: &str = "todo";
const BASH_TOOL: &str = "bash";
const PRINCIPLE_PREFIX: &str = "principle-";

/// What the check reads: the transcript file, the playbooks loaded for the run, the directory whose `principle-*` skills count, and whether the lane's seat has todo.
pub struct Subject<'a> {
    pub transcript: &'a Path,
    pub playbooks: &'a [PlaybookFile],
    pub skills: &'a [Skill],
    pub seat_has_todo: bool,
    pub active: bool,
    /// Whether the run has the factory on, so factory playbook blocks are the ones it sent.
    pub factory: bool,
    /// Whether the run has online research on, so researchOnline playbook blocks are the ones it sent.
    pub research_online: bool,
    /// The transcript of each child lane the lane started, or why it is unchecked.
    pub children: &'a [Result<PathBuf, String>],
}

/// The outcome: the verdict, the lines `frank lane check` prints (empty when the check did not run), and whether the lane passes under `strict`.
pub struct Check {
    pub verdict: WorkflowVerdict,
    pub lines: Vec<String>,
    pub passed: bool,
}

/// A successful `read` or `bash` `toolResult` record: the call id it answers, the tool that ran and its text.
pub(super) struct ToolResult {
    id: String,
    name: String,
    text: String,
    details: Option<Value>, // Producer details: a non-summary read puts its window start there as `startLine`.
}

/// The tool calls the check looks at. Every other call is dropped on parse.
pub(super) enum Call {
    /// A `read` call: id, path, and window offset — the window ties a page to its source lines.
    Read {
        id: String,
        path: String,
        offset: Option<u64>,
    },
    /// A `bash` call, keyed by id so its result can be credited.
    Bash { id: String, command: String },
    /// An `edit` or `write` call and the path it touched. Touch-only: it never reads.
    Touch(String),
    /// A `todo` call and its arguments.
    Todo(Value),
}

/// Whether `call` touches `token`: a `read`, `edit` or `write` of a path ending in it (or it
/// ending in that path), or a `bash` command naming it as a path.
fn touches(call: &Call, token: &str) -> bool {
    match call {
        Call::Read { path, .. } | Call::Touch(path) => {
            let path = without_selector(path).strip_prefix("./").unwrap_or(without_selector(path));
            let token = token.strip_prefix("./").unwrap_or(token);
            !path.is_empty()
                && !token.is_empty()
                && (Path::new(path).ends_with(token) || Path::new(token).ends_with(path))
        }
        Call::Bash { command, .. } => names_path(command, token),
        Call::Todo(_) => false,
    }
}

/// Whether `call` reads `needle`: a `read` of a path that holds it, or a `bash` command that names it.
fn reads(call: &Call, needle: &str) -> bool {
    match call {
        Call::Read { path, .. } => path.contains(needle),
        Call::Bash { command, .. } => command.contains(needle),
        Call::Touch(_) | Call::Todo(_) => false,
    }
}

/// A `read` path without its `:<selector>` suffix, such as `:1-60`.
fn without_selector(path: &str) -> &str {
    match path.rsplit_once(':') {
        Some((head, selector)) if !selector.contains('/') => head,
        _ => path,
    }
}

/// Whether `command` names `path` after a token boundary: the start, whitespace, a quote, `/`,
/// `~`, `<`, `=`, `(` or a backtick before it, and whitespace, a quote, `:`, `;`, `|`, `&`, `)`,
/// `>` or a backtick after it. So a longer file that starts with `path` names another file.
fn names_path(command: &str, path: &str) -> bool {
    command.match_indices(path).any(|(start, _)| {
        let before_ok = command[..start].chars().next_back().is_none_or(|before| {
            before.is_whitespace()
                || matches!(before, '"' | '\'' | '/' | '~' | '<' | '=' | '(' | '`')
        });
        let after_ok = command[start + path.len()..].chars().next().is_none_or(|after| {
            after.is_whitespace()
                || matches!(after, '"' | '\'' | ':' | ';' | '|' | '&' | ')' | '>' | '`')
        });
        before_ok && after_ok
    })
}

struct Transcript {
    request: String,
    calls: Vec<Call>,
    results: Vec<ToolResult>,
    /// The lane's last assistant text, which is the final report it handed its owner.
    report: Option<String>,
}

/// The fields of a transcript line that decide whether it can change the verdict. The check runs
/// at settle on the daemon's main loop, and most lines cannot change it, so this borrowed decode
/// spares them the full `Value` tree. A line it cannot decode takes the full parse.
#[derive(Deserialize)]
struct Header<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<&'a str>,
    #[serde(borrow)]
    message: Option<MessageHeader<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageHeader<'a> {
    #[serde(borrow)]
    role: Option<&'a str>,
    #[serde(borrow)]
    tool_name: Option<&'a str>,
    is_error: Option<bool>,
}

impl Header<'_> {
    fn can_affect(&self, needs_request: bool) -> bool {
        let Some(message) = &self.message else {
            return false;
        };
        match message.role {
            Some("assistant") => true,
            Some("toolResult") => keeps_result(message.tool_name, message.is_error),
            Some("user") => needs_request && self.kind == Some("message"),
            _ => false,
        }
    }
}

/// Whether a `toolResult` record can earn credit: a `read` or `bash` run that reported success
/// (`isError` exactly boolean false).
fn keeps_result(tool_name: Option<&str>, is_error: Option<bool>) -> bool {
    matches!(tool_name, Some(READ_TOOL | BASH_TOOL)) && is_error == Some(false)
}

/// The playbook the request declares, unless it names none or a `NO_PLAYBOOK_TOKENS` token.
pub fn declared_playbook(request: &str) -> Option<&str> {
    playbook_named(request).filter(|named| {
        !NO_PLAYBOOK_TOKENS
            .iter()
            .any(|token| named.eq_ignore_ascii_case(token))
    })
}

/// `verdict_only` stops at a request that declares no playbook: no later line can change that verdict.
fn parse(text: &str, verdict_only: bool) -> anyhow::Result<Transcript> {
    let mut request = None;
    let mut calls = Vec::new();
    let mut results = Vec::new();
    let mut report = None;
    for line in text.lines() {
        if serde_json::from_str::<Header>(line).is_ok_and(|header| !header.can_affect(request.is_none())) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(record) = record.as_object() else {
            continue;
        };
        let message = record.get("message");
        let role = message.and_then(|m| m.get("role")).and_then(Value::as_str);
        let content = message.and_then(|m| m.get("content"));
        let is_message = record.get("type").and_then(Value::as_str) == Some("message");
        if request.is_none() && is_message && role == Some("user") {
            let text = text_of(content);
            let stop = verdict_only && declared_playbook(&text).is_none();
            request = Some(text);
            if stop {
                break;
            }
        }
        if role == Some("toolResult") {
            let tool_name = message.and_then(|m| m.get("toolName")).and_then(Value::as_str);
            let is_error = message.and_then(|m| m.get("isError")).and_then(Value::as_bool);
            if keeps_result(tool_name, is_error) {
                results.push(ToolResult {
                    id: message.and_then(|m| m.get("toolCallId")).and_then(Value::as_str).unwrap_or_default().to_owned(),
                    name: tool_name.unwrap_or_default().to_owned(),
                    text: text_of(content),
                    details: message.and_then(|m| m.get("details")).cloned(),
                });
            }
        }
        if role != Some("assistant") {
            continue;
        }
        let said = text_of(content);
        if !said.is_empty() {
            report = Some(said);
        }
        for part in content.and_then(Value::as_array).into_iter().flatten() {
            if part.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let arguments = part.get("arguments").cloned().unwrap_or(Value::Null);
            let name = part.get("name").and_then(Value::as_str);
            match name {
                Some(READ_TOOL) => calls.push(Call::Read {
                    id: part.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    path: arguments.get("path").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    offset: arguments.get("offset").and_then(Value::as_u64),
                }),
                Some(BASH_TOOL) => calls.push(Call::Bash {
                    id: part.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    command: arguments.get("command").and_then(Value::as_str).unwrap_or_default().to_owned(),
                }),
                Some(TODO_TOOL) => calls.push(Call::Todo(arguments)),
                Some(name) if TOUCH_TOOLS.contains(&name) => calls.push(Call::Touch(
                    arguments
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                )),
                _ => {}
            }
        }
    }
    let Some(request) = request else {
        bail!("transcript has no user message");
    };
    Ok(Transcript {
        request,
        calls,
        results,
        report,
    })
}

/// The string values inside a `todo` call's arguments, decoded: a quote in a step is the character, not its JSON escape.
fn string_values(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(string_values)
            .collect::<Vec<_>>()
            .join(" "),
        Value::Object(fields) => fields
            .values()
            .map(string_values)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .map(|part| part.get("text").and_then(Value::as_str).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// The tokens a `playbook:` label may give in place of a playbook name: the brief says no playbook
/// applies. The check reads them as `no_playbook`, never as a playbook to look up.
const NO_PLAYBOOK_TOKENS: [&str; 2] = ["none", "n/a"];

/// The name the first `playbook:` label of the brief names, at any word boundary, ASCII
/// case-insensitively. A label that starts a line names its playbook whatever the token (the spawn
/// writes `playbook: bug-fix`). A root brief states it mid-line as `Playbook: bug-fix.md.`, and
/// there the token must end in `.md`, so prose such as `playbook: it names your steps` names no
/// playbook. A template placeholder such as `playbook: <file>.md` is always passed over.
pub fn playbook_named(request: &str) -> Option<&str> {
    let lower = request.to_ascii_lowercase();
    lower.match_indices("playbook:").find_map(|(start, label)| {
        let before = &request[..start];
        if before.chars().next_back().is_some_and(is_word_char) {
            return None;
        }
        let line_start = before.trim_end_matches([' ', '\t']);
        let line_start = line_start.is_empty() || line_start.ends_with('\n');
        let token = request[start + label.len()..]
            .split_whitespace()
            .next()?
            .trim_start_matches(['`', '\'', '"', '*', '[', '('])
            .trim_end_matches(['.', ',', ';', ':', ')', ']', '}', '*', '\'', '"', '`']);
        let named = !token.is_empty() && !token.contains(['<', '>']);
        (named && (line_start || token.ends_with(".md"))).then_some(token)
    })
}

/// The `principle-*` skills in `skills`, as the names after the prefix, sorted.
fn known_principles(skills: &[Skill]) -> Vec<String> {
    let mut names: Vec<String> = skills
        .iter()
        .filter_map(|skill| skill.name.strip_prefix(PRINCIPLE_PREFIX).map(str::to_owned))
        .collect();
    names.sort();
    names
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(start, found)| {
        let before = text[..start].chars().next_back();
        let after = text[start + found.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// The principle skills `playbook` names, by full skill name.
fn named_principles(playbook: &str, known: &[String]) -> Vec<String> {
    known
        .iter()
        .filter(|name| has_word(playbook, &format!("{PRINCIPLE_PREFIX}{name}")))
        .map(|name| format!("{PRINCIPLE_PREFIX}{name}"))
        .collect()
}

/// A principle leaf a `Principles` section of the lane's final report claims, and whether a
/// `read` call opened it. Naming a leaf in that section is a claim to have read it, so one no call
/// backs is a claim the transcript contradicts.
struct Claim {
    principle: String,
    read: bool,
}

/// The principle leaves `report` claims, sorted, each with whether a `read` call opened it. Only a
/// `Principles` section claims: a leaf the report quotes in a fenced run or names in a sentence
/// about another lane is a mention, not a claim, and a name no skill in `known` holds is a
/// placeholder rather than a leaf the lane could read. The path of that call is `skill://<leaf>` or
/// the leaf's `SKILL.md`, and both hold the leaf's name.
fn claims(report: Option<&str>, calls: &[Call], known: &[String]) -> Vec<Claim> {
    let Some(report) = report else {
        return Vec::new();
    };
    let mut named = BTreeSet::new();
    let mut claiming = false;
    for block in blocks(report) {
        if opens_principles(block) {
            claiming = true;
        } else if claiming && opens_section(block) {
            claiming = false;
        }
        if claiming {
            collect_claims(block, known, &mut named);
        }
    }
    named
        .into_iter()
        .map(|principle| Claim {
            read: calls.iter().any(|call| reads(call, &principle)),
            principle,
        })
        .collect()
}

/// The report's blocks: the runs of lines between blank ones.
fn blocks(report: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut start = None;
    let mut offset = 0;
    for line in report.split_inclusive('\n') {
        if line.trim().is_empty() {
            if let Some(from) = start.take() {
                blocks.push(&report[from..offset]);
            }
        } else if start.is_none() {
            start = Some(offset);
        }
        offset += line.len();
    }
    if let Some(from) = start {
        blocks.push(&report[from..]);
    }
    blocks
}

/// A block's first line, without its leading markdown, lower-cased.
fn opening(block: &str) -> String {
    block
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches(['#', '*', '_', ' ', '\t'])
        .to_lowercase()
}

/// Whether `block` opens a `Principles` section, on a heading, a bold label or a plain line.
fn opens_principles(block: &str) -> bool {
    opening(block)
        .strip_prefix("principles")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric()))
}

/// Whether `block` heads a section of its own, as a heading or a bold label does, and so ends the
/// section before it.
fn opens_section(block: &str) -> bool {
    let first = block.trim_start();
    first.starts_with('#') || first.starts_with("**")
}

/// The leaves `text` claims: each `principle-<name>` whose name an installed skill holds.
fn collect_claims(text: &str, known: &[String], named: &mut BTreeSet<String>) {
    for (start, _) in text.match_indices(PRINCIPLE_PREFIX) {
        if text[..start].chars().next_back().is_some_and(is_word_char) {
            continue;
        }
        let rest = &text[start + PRINCIPLE_PREFIX.len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
            .unwrap_or(rest.len());
        let name = rest[..end].trim_end_matches('-');
        if known.iter().any(|skill| skill.as_str() == name) {
            named.insert(format!("{PRINCIPLE_PREFIX}{name}"));
        }
    }
}

fn normal(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '`' | '*' | '_'))
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn lead(step: &str, words: usize) -> String {
    normal(step)
        .split(' ')
        .take(words)
        .collect::<Vec<_>>()
        .join(" ")
}

fn mark(ok: bool, yes: &str) -> String {
    if ok {
        yes.to_owned()
    } else {
        "MISSING".to_owned()
    }
}

/// A check that did not run: no lines, not passed.
fn unchecked(reason: String) -> Check {
    Check {
        verdict: WorkflowVerdict::Unchecked { reason },
        lines: Vec::new(),
        passed: false,
    }
}

/// Runs the check on one transcript. Never returns an error: a failure is `WorkflowVerdict::Unchecked { reason }`, and a brief with no `playbook:` line is `NoPlaybook`.
pub fn check(subject: &Subject<'_>, strict: bool, words: usize) -> Check {
    let text = match fs::read_to_string(subject.transcript) {
        Ok(text) => text,
        Err(error) => return unchecked(format!("reading {}: {error}", subject.transcript.display())),
    };
    let mut session = match parse(&text, true) {
        Ok(session) => session,
        Err(error) => return unchecked(format!("{error:#}")),
    };
    let mut children_read = 0;
    let mut why = Vec::new();
    for child in subject.children {
        match child_calls(child) {
            Ok((calls, results)) => {
                children_read += 1;
                session.calls.extend(calls);
                session.results.extend(results);
            }
            Err(reason) => {
                if !why.contains(&reason) {
                    why.push(reason);
                }
            }
        }
    }
    let Some(named) = declared_playbook(&session.request) else {
        return Check {
            verdict: WorkflowVerdict::NoPlaybook,
            lines: Vec::new(),
            passed: false,
        };
    };
    let stem = playbook_stem(named);
    let Some(playbook) = subject
        .playbooks
        .iter()
        .find(|playbook| playbook.name() == stem)
    else {
        return unchecked(format!(
            "playbook {named} not found in the playbooks directories"
        ));
    };
    if subject.skills.is_empty() {
        return unchecked("no skills input: principle-* reads cannot be checked".to_owned());
    }
    let inserted = match playbook_source(playbook) {
        Ok(inserted) => inserted,
        Err(error) => return unchecked(format!("{error:#}")),
    };
    let explicit_research = session
        .request
        .lines()
        .any(|line| line.trim().starts_with("Research:"));
    let research_online = if explicit_research {
        research_online(subject.research_online, &session.request)
    } else {
        let on = render_playbook(&inserted, subject.factory, true);
        let off = render_playbook(&inserted, subject.factory, false);
        if session.request.contains(on.trim()) {
            true
        } else if session.request.contains(off.trim()) {
            false
        } else {
            subject.research_online
        }
    };
    let steps = match playbook.steps(subject.factory, research_online) {
        Ok(steps) => steps,
        Err(error) => return unchecked(format!("{error:#}")),
    };
    let body = match fs::read_to_string(playbook.path()) {
        Ok(body) => render_playbook(&body, subject.factory, research_online),
        Err(error) => {
            return unchecked(format!("reading {}: {error}", playbook.path().display()));
        }
    };
    let known = known_principles(subject.skills);
    let principles = named_principles(&body, &known);
    let claims = claims(session.report.as_deref(), &session.calls, &known);
    let credits = credit::step_credits(&body);
    // Credit aligns to steps by position, so it is safe only when both counts agree. A playbook
    // written with headings instead of numbered items (or a fenced numbered example) makes the
    // counts differ; then no step earns touch credit rather than a misaligned step's credit.
    let aligned = credits.len() == steps.len();
    let steps: Vec<(usize, String, Vec<String>)> = steps
        .into_iter()
        .enumerate()
        .map(|(index, (number, text))| {
            (
                number,
                lead(&text, words),
                if aligned {
                    credits.get(index).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                },
            )
        })
        .collect();
    // The launch rendered the branch its target project or brief selected, so the request carries that branch.
    let sent = render_playbook(&inserted, subject.factory, research_online);
    let sent = session.request.contains(sent.trim());
    let mut outcome = evaluate(
        playbook,
        &body,
        &session.results,
        &steps,
        &principles,
        &claims,
        &session.calls,
        subject,
        sent,
        strict,
    );
    if !subject.children.is_empty() {
        let reasons = if why.is_empty() {
            String::new()
        } else {
            format!(" ({})", why.join("; "))
        };
        let unchecked = subject.children.len() - children_read;
        outcome.lines.insert(
            0,
            format!("children: {children_read} read, {unchecked} unchecked{reasons}"),
        );
    }
    outcome
}

/// The reads and bash commands one child transcript made, or why the child is unchecked. A child's
/// `todo` copies do not count: they show the child copied its own steps, not that the lane did.
fn child_calls(child: &Result<PathBuf, String>) -> Result<(Vec<Call>, Vec<ToolResult>), String> {
    let path = child.clone()?;
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    parse(&text, false)
        .map(|session| {
            (
                session
                    .calls
                    .into_iter()
                    .filter(|call| !matches!(call, Call::Todo(_)))
                    .collect(),
                session.results,
            )
        })
        .map_err(|error| format!("{error:#}"))
}

/// One line per item the playbook asks for, one per `principle-*` leaf the report claims and no
/// read backs, and a verdict line. The playbook must be read to pass: it counts as read when the
/// first user message carried its whole text, or a read or bash result showed it. A brief that
/// only names the playbook, or carries part of it, earns nothing. With `strict` no step,
/// named principle or claimed leaf may be missing either. A seat with no todo tool owes no step
/// copies, so its steps print one summary line instead. Each step is already reduced to its lead words. A step a still-running lane has not reached prints `PENDING` and is no gap.
fn evaluate(
    playbook: &PlaybookFile,
    body: &str,
    results: &[ToolResult],
    steps: &[(usize, String, Vec<String>)],
    principles: &[String],
    claims: &[Claim],
    calls: &[Call],
    subject: &Subject<'_>,
    sent: bool,
    strict: bool,
) -> Check {
    let name = playbook
        .path()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let read_by = |needle: &str| calls.iter().any(|call| reads(call, needle));
    let read = sent || credit::playbook_read_credited(calls, results, body, playbook);
    let mut lines = vec![format!("{} playbook {name}", mark(read, "read   "))];
    let todo = normal(
        &calls
            .iter()
            .filter_map(|call| match call {
                Call::Todo(arguments) => Some(string_values(arguments)),
                Call::Read { .. } | Call::Bash { .. } | Call::Touch(_) => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
    );
    let mut gaps = 0;
    if subject.seat_has_todo {
        for (number, step, credit) in steps {
            let copied = todo.contains(step);
            let touched = credit
                .iter()
                .any(|token| calls.iter().any(|call| touches(call, token)));
            gaps += usize::from(!(copied || touched || subject.active));
            let mark = if copied {
                "copied "
            } else if touched {
                "touched "
            } else if subject.active {
                "PENDING"
            } else {
                "MISSING"
            };
            lines.push(format!("{mark} step {number}: {step}"));
        }
    } else {
        lines.push(format!(
            "NOT-REQUIRED {} steps: the seat has no todo tool",
            steps.len()
        ));
    }
    for principle in principles {
        let ok = read_by(principle);
        gaps += usize::from(!ok);
        lines.push(format!("{} {principle}", mark(ok, "read   ")));
    }
    let mut unread = 0;
    for claim in claims.iter().filter(|claim| !claim.read) {
        unread += 1;
        lines.push(format!("CLAIMED-NOT-READ {}", claim.principle));
    }
    let (tag, verdict) = match (read, gaps, unread) {
        (false, _, _) => ("FAIL", WorkflowVerdict::Unread),
        (true, 0, 0) => ("PASS", WorkflowVerdict::Pass),
        (true, missing, unseen) => (
            "READ",
            WorkflowVerdict::Gaps {
                gaps: missing,
                claims: unseen,
            },
        ),
    };
    lines.push(format!(
        "check-playbook-steps {tag} {name} gaps={gaps} claims={unread}"
    ));
    let passed = read && !(strict && (gaps > 0 || unread > 0));
    Check {
        verdict,
        lines,
        passed,
    }
}
