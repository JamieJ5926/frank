//! Plan mode: the read-only tool set and the instruction block that asks for a plan instead of an
//! edit. The live on/off state and the reinstall it forces live on `Chat` in `runtime`.
//! Separately, the chat's finish plan is its todo list, worked through by daemon ask rounds.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::prompt::{PromptSections, PromptTexts, Text};
use frank_fs::path_utils::resolve_to_cwd;
use frank_loader::prompt::Section;
use frank_tool_api::todo::{TodoItem, TodoPhase, TodoStatus};
use frank_types::ToolName;

pub const PLAN_STALL_MS: i64 = 15 * 60 * 1000;
pub const PLAN_OBJECTIVE: &str = "Work through this chat's to-do list (its finish plan)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    Free,
    Running,
    WaitingOnUser,
    BlockedOther,
    Done,
}

pub fn item_state(item: &TodoItem) -> ItemState {
    match item.status {
        TodoStatus::Pending => ItemState::Free,
        TodoStatus::InProgress => ItemState::Running,
        TodoStatus::Blocked => {
            if item.blocker.as_deref().is_some_and(|reason| {
                reason.trim().to_lowercase().starts_with("waiting on the user")
            }) {
                ItemState::WaitingOnUser
            } else {
                ItemState::BlockedOther
            }
        }
        TodoStatus::Completed | TodoStatus::Abandoned => ItemState::Done,
    }
}

/// A running job or child, with its stable identity separate from its display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWork {
    pub key: String,
    pub name: String,
    /// The child's id and label, which a to-do row may name it by.
    pub aliases: Vec<String>,
}

impl PlanWork {
    /// Whether `text` names this work: by its key, or by an alias that reads as a unit's name (two
    /// capitals or more and a small letter, so `verify` and `CI` match no ordinary word).
    pub fn named_in(&self, text: &str) -> bool {
        holds_word(text, &self.key)
            || self.aliases.iter().any(|alias| {
                alias.chars().filter(|c| c.is_uppercase()).count() >= 2
                    && alias.chars().any(char::is_lowercase)
                    && holds_word(text, alias)
            })
    }
}

/// Whether `word` stands in `text` with no letter or digit against either end.
fn holds_word(text: &str, word: &str) -> bool {
    !word.is_empty()
        && text.match_indices(word).any(|(at, _)| {
            !text[..at].ends_with(char::is_alphanumeric)
                && !text[at + word.len()..].starts_with(char::is_alphanumeric)
        })
}

/// The finish plan in list order within each group. The mark also sees moves between phases.
#[derive(Debug, Default)]
pub struct PlanState {
    pub free: Vec<String>,
    pub running: Vec<String>,
    /// Open items whose text names running work: they are running whatever their mark says.
    pub held: Vec<String>,
    /// Blocked items whose blocker names a time still ahead: they rest until it comes.
    pub timed: Vec<(String, Option<String>)>,
    pub waiting: Vec<(String, Option<String>)>,
    pub blocked_other: Vec<(String, Option<String>)>,
    pub done: Vec<String>,
    /// Every item in list order, across the groups above.
    pub order: Vec<String>,
    pub mark: String,
}

impl PlanState {
    pub fn of(phases: &[TodoPhase]) -> Result<Self> {
        let mut state = Self {
            mark: serde_json::to_string(phases).context("todo phases to JSON")?,
            ..Self::default()
        };
        for item in phases.iter().flat_map(|phase| &phase.tasks) {
            state.order.push(item.content.clone());
            match item_state(item) {
                ItemState::Free => state.free.push(item.content.clone()),
                ItemState::Running => state.running.push(item.content.clone()),
                ItemState::WaitingOnUser => {
                    state.waiting.push((item.content.clone(), item.blocker.clone()));
                }
                ItemState::BlockedOther => {
                    state.blocked_other.push((item.content.clone(), item.blocker.clone()));
                }
                ItemState::Done => state.done.push(item.content.clone()),
            }
        }
        Ok(state)
    }

    /// Moves every open item that names running work to `held`. The to-do tool keeps one item in
    /// progress, so an item started beside others reads as free while its job runs.
    pub fn hold_named(&mut self, work: &[PlanWork]) {
        let names = |text: &str| work.iter().any(|w| w.named_in(text));
        self.held.extend(self.free.extract_if(.., |item| names(item)));
        self.held.extend(self.running.extract_if(.., |item| names(item)));
        self.held.extend(
            self.blocked_other
                .extract_if(.., |(item, reason)| {
                    names(item) || reason.as_deref().is_some_and(names)
                })
                .map(|(item, _)| item),
        );
    }

    /// Moves every blocked item whose blocker names a time still ahead to `timed`. A time that has
    /// come leaves the row in `blocked_other`, free again and starting a round. A row whose text or
    /// blocker names running work waits on that work first and stays for `hold_named`.
    pub fn hold_timed(&mut self, now_ms: i64, work: &[PlanWork]) {
        let names = |text: &str| work.iter().any(|w| w.named_in(text));
        self.timed.extend(self.blocked_other.extract_if(.., |(item, reason)| {
            !names(item)
                && !reason.as_deref().is_some_and(names)
                && reason.as_deref().is_some_and(|reason| {
                    crate::plan_wait::rest_until_ms(reason, now_ms)
                        .is_some_and(|until| until > now_ms)
                })
        }));
    }

    /// An in-progress mark alone is not evidence that anyone is still working.
    pub fn starts_round(&self, running_work: usize, claimed: &Option<String>) -> bool {
        !self.free.is_empty()
            || !self.blocked_other.is_empty()
            || (!self.running.is_empty()
                && (running_work == 0
                    || self.running.iter().any(|item| claimed.as_deref() != Some(item.as_str()))))
    }

    /// Only done items, items waiting on the user and items waiting on a time may remain.
    pub fn exit_met(&self) -> bool {
        self.free.is_empty()
            && self.running.is_empty()
            && self.held.is_empty()
            && self.timed.is_empty()
            && self.blocked_other.is_empty()
    }

    pub fn has_items(&self) -> bool {
        !self.exit_met() || !self.waiting.is_empty() || !self.done.is_empty()
    }

    /// A job's display line changes with elapsed time. Only its identity counts toward the mark.
    /// The mark is only ever compared, and every save of the plan ask holds it twice, so it is a
    /// digest and not the list.
    pub fn mark_with(&self, work: &[PlanWork]) -> String {
        let mut keys: Vec<_> = work.iter().map(|w| w.key.as_str()).collect();
        keys.sort_unstable();
        // A plan with no row waiting on a time keeps the digest it had before that group existed,
        // so an upgrade starts no round of its own.
        let mut material = format!("{}\n{keys:?}", self.mark);
        if !self.timed.is_empty() {
            let timed: Vec<_> = self.timed.iter().map(|(item, _)| item.as_str()).collect();
            material.push_str(&format!("\n{timed:?}"));
        }
        format!("{:x}", Sha256::digest(material.as_bytes()))
    }
}

/// Where one row stands in a round's prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowState {
    Free,
    /// Marked in progress with nothing running for it.
    Unowned,
    Running,
    Waiting(Option<String>),
    Timed(Option<String>),
    Blocked(Option<String>),
    Done,
}

impl RowState {
    fn label(&self) -> &'static str {
        match self {
            RowState::Free => "free to start",
            RowState::Unowned => "in progress with nothing running",
            RowState::Running => "running",
            RowState::Waiting(_) => "waiting on the user",
            RowState::Timed(_) => "waiting on a time",
            RowState::Blocked(_) => "blocked",
            RowState::Done => "done",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            RowState::Waiting(reason) | RowState::Timed(reason) | RowState::Blocked(reason) => {
                reason.as_deref()
            }
            _ => None,
        }
    }
}

/// What one round's prompt told the model about the list and the running work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRows {
    rows: Vec<(String, RowState)>,
    order: Vec<String>,
    work: Vec<PlanWork>,
}

impl PlanRows {
    fn of(state: &PlanState, work: &[PlanWork], claimed: &Option<String>) -> Self {
        let owned = |item: &&String| claimed.as_deref() == Some(item.as_str());
        let mut rows = Vec::new();
        rows.extend(state.free.iter().map(|item| (item.clone(), RowState::Free)));
        rows.extend(state.running.iter().map(|item| {
            let row = if owned(&item) { RowState::Running } else { RowState::Unowned };
            (item.clone(), row)
        }));
        rows.extend(state.held.iter().map(|item| (item.clone(), RowState::Running)));
        rows.extend(state.blocked_other.iter().map(|(item, reason)| {
            (item.clone(), RowState::Blocked(reason.clone()))
        }));
        rows.extend(state.timed.iter().map(|(item, reason)| {
            (item.clone(), RowState::Timed(reason.clone()))
        }));
        rows.extend(state.waiting.iter().map(|(item, reason)| {
            (item.clone(), RowState::Waiting(reason.clone()))
        }));
        rows.extend(state.done.iter().map(|item| (item.clone(), RowState::Done)));
        Self { rows, order: state.order.clone(), work: work.to_vec() }
    }
}

/// A round's plan text, and what the model has been told once it is sent.
#[derive(Debug, Clone)]
pub struct RoundBlock {
    pub text: String,
    /// The whole list, when `text` holds only the changes: sent instead when a summary has since
    /// taken the last full list out of context.
    pub full: Option<String>,
    pub rows: PlanRows,
}

/// A plan rests until `until_ms`, or until the list or running work differs from `mark`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWait {
    pub until_ms: i64,
    pub mark: String,
}

/// The list and outstanding work for one daemon round: whole when `shown` is `None`, else what
/// changed since `shown`.
pub fn round_block(
    state: &PlanState,
    work: &[PlanWork],
    stalled: bool,
    claimed: &Option<String>,
    shown: Option<&PlanRows>,
) -> RoundBlock {
    let rows = PlanRows::of(state, work, claimed);
    let mut tail = String::from("\n\nWhile work runs, the next round waits for a job result, a message or a list change. If a row free to start can be worked right now, add \"wait_minutes\": 0 to the json block. If a next step waits on a time, add the minutes until then as \"wait_minutes\".");
    if stalled {
        let names = work.iter().map(|w| w.name.as_str())
            .chain(state.running.iter().map(String::as_str))
            .chain(state.blocked_other.iter().map(|(item, _)| item.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        if !names.is_empty() {
            tail.push_str(&format!("\n\nNo progress for 15 minutes from: {names}. Check on it this round: stop it or fix it, or mark its item waiting on the user with the question. Do not repeat its failing command. This is said once for this standstill."));
        }
    }
    let mut full = full_list(state, work, claimed);
    full.push_str(&tail);
    match shown {
        None => RoundBlock { text: full, full: None, rows },
        Some(shown) => {
            let mut text = changes(shown, &rows);
            text.push_str(&tail);
            RoundBlock { text, full: Some(full), rows }
        }
    }
}

fn full_list(state: &PlanState, work: &[PlanWork], claimed: &Option<String>) -> String {
    let mut text = String::from("Free to start (work these in plan order):");
    for item in &state.free {
        text.push_str("\n- ");
        text.push_str(item);
    }
    for item in &state.running {
        if claimed.as_deref() != Some(item.as_str()) {
            text.push_str(&format!("\n- {item} (marked in_progress with nothing running for it)"));
        }
    }
    if !state.blocked_other.is_empty() {
        text.push_str("\n\nBlocked on something other than the user (unblock these or mark them waiting on the user with the blocker `Waiting on the user: <question>`):");
        append_blocked(&mut text, &state.blocked_other);
    }
    text.push_str("\n\nRunning (already started; do not start again):");
    for item in state.running.iter()
        .filter(|item| claimed.as_deref() == Some(item.as_str()))
        .chain(&state.held)
        .chain(work.iter().map(|w| &w.name))
    {
        text.push_str("\n- ");
        text.push_str(item);
    }
    text.push_str("\n\nWaiting on the user (do not start):");
    append_blocked(&mut text, &state.waiting);
    if !state.timed.is_empty() {
        text.push_str("\n\nWaiting on a time (do not start):");
        append_blocked(&mut text, &state.timed);
    }
    text.push_str("\n\nKeep this list true as you work: mark an item in_progress when you start it, completed when it is done with its proof, and blocked with the blocker `Waiting on the user: <question>` when it waits on the user, or with a blocker naming the running job or agent or the time it waits for. This list is the chat's exit condition: the plan rests only when every item is done, waiting on the user or waiting for a time.");
    text
}

/// What `now` holds that `before` did not, then a count of the rows that did not change.
fn changes(before: &PlanRows, now: &PlanRows) -> String {
    const GROUPS: [&str; 8] = [
        "Added", "Finished", "Now free to start", "Now running", "Now in progress with nothing running",
        "Now blocked or waiting on the user", "Now waiting on a time (do not start)", "Removed from the list",
    ];
    let mut groups: [Vec<String>; 8] = Default::default();
    let mut unchanged: Vec<&'static str> = Vec::new();
    let old: HashMap<&str, &RowState> = before.rows.iter().map(|(item, row)| (item.as_str(), row)).collect();
    for (item, row) in &now.rows {
        let group = match old.get(item.as_str()) {
            Some(was) if *was == row => {
                unchanged.push(row.label());
                continue;
            }
            None => 0,
            Some(_) => match row {
                RowState::Done => 1,
                RowState::Free => 2,
                RowState::Running => 3,
                RowState::Unowned => 4,
                RowState::Waiting(_) | RowState::Blocked(_) => 5,
                RowState::Timed(_) => 6,
            },
        };
        let mut line = item.clone();
        if group == 0 {
            line.push_str(&format!(" ({})", row.label()));
        }
        if let Some(reason) = row.reason() {
            line.push_str(": ");
            line.push_str(reason);
        }
        groups[group].push(line);
    }
    let present: HashSet<&str> = now.rows.iter().map(|(item, _)| item.as_str()).collect();
    groups[7].extend(
        before.rows.iter().filter(|(item, _)| !present.contains(item.as_str())).map(|(item, _)| item.clone()),
    );
    let mut text = String::from("Changes to the to-do list since the last round's prompt:");
    let had: HashSet<&str> = before.work.iter().map(|w| w.key.as_str()).collect();
    let has: HashSet<&str> = now.work.iter().map(|w| w.key.as_str()).collect();
    let started = now.work.iter().filter(|w| !had.contains(w.key.as_str())).map(|w| w.name.clone()).collect();
    // A job's line carries its state and clock as last seen, so an ended job is named by its id; a
    // child, which has aliases, by its line.
    let ended = before
        .work
        .iter()
        .filter(|w| !has.contains(w.key.as_str()))
        .map(|w| if w.aliases.is_empty() { w.key.clone() } else { w.name.clone() })
        .collect();
    let mut any = false;
    for (title, lines) in GROUPS.iter().copied().zip(groups)
        .chain([("Jobs started (do not start again)", started), ("Jobs ended", ended)])
    {
        let lines: Vec<String> = lines;
        if lines.is_empty() {
            continue;
        }
        any = true;
        text.push_str(&format!("\n{title}:"));
        for line in lines {
            text.push_str("\n- ");
            text.push_str(&line);
        }
    }
    let were = before.order.iter().map(String::as_str).filter(|item| present.contains(item));
    let are = now.order.iter().map(String::as_str).filter(|item| old.contains_key(item));
    if !were.eq(are) {
        any = true;
        text.push_str("\nThe order of the list changed.");
    }
    if !any {
        text.push_str("\nNothing changed.");
    }
    let counts = [
        RowState::Free, RowState::Unowned, RowState::Running, RowState::Blocked(None),
        RowState::Waiting(None), RowState::Timed(None), RowState::Done,
    ]
    .iter()
    .map(|row| row.label())
    .filter_map(|label| {
        let count = unchanged.iter().filter(|seen| **seen == label).count();
        (count > 0).then(|| format!("{count} {label}"))
    })
    .collect::<Vec<_>>()
    .join(", ");
    text.push_str(&format!(
        "\n\n{} other rows are unchanged ({counts}). Call `todo` with `view` to see the whole list.",
        unchanged.len()
    ));
    text
}

fn append_blocked(text: &mut String, items: &[(String, Option<String>)]) {
    for (item, blocker) in items {
        text.push_str("\n- ");
        text.push_str(item);
        if let Some(reason) = blocker {
            text.push_str(": ");
            text.push_str(reason);
        }
    }
}

/// The settings key that names the instruction file.
pub const INSTRUCTION_KEY: &str = "plan.instruction";

/// The instruction file `plan.instruction` defaults to, also the key that admits the seeded copy.
pub const DEFAULT_INSTRUCTION: &str = "assets/prompts/plan_mode.md";

/// The prompt `/plan-review` sends once plan mode ends: `Text::PlanReview`.
pub fn execute_prompt(texts: &PromptTexts) -> &str {
    texts.get(Text::PlanReview)
}

/// The tool set a run offers: everything `names` holds outside plan mode, the read-only set inside
/// it. The one place the plan flag decides what a run may call.
pub fn offered(names: Vec<ToolName>, plan: bool) -> Vec<ToolName> {
    if plan { narrow(&names) } else { names }
}

/// `names` narrowed to the plan-mode set: the read-only tools, in `names` order.
fn narrow(names: &[ToolName]) -> Vec<ToolName> {
    let mut kept = Vec::with_capacity(names.len());
    for name in names {
        if crate::tool_table::is_read_only(*name) && !kept.contains(name) {
            kept.push(*name);
        }
    }
    kept
}

/// The instruction text for the `plan.instruction` value `rel`, resolved against `agent_dir` like
/// every other path setting: the file there when it exists, else the seeded default `Text::PlanMode`
/// when `rel` is `DEFAULT_INSTRUCTION`, else an error naming `INSTRUCTION_KEY` and `rel`.
pub fn instruction(rel: &str, agent_dir: &Path, texts: &PromptTexts) -> Result<String> {
    let path =
        resolve_to_cwd(rel, agent_dir).with_context(|| format!("{INSTRUCTION_KEY} names {rel}"))?;
    let text = if path.is_file() {
        fs::read_to_string(&path).with_context(|| format!("{INSTRUCTION_KEY} names {rel}"))?
    } else if rel == DEFAULT_INSTRUCTION {
        texts.get(Text::PlanMode).to_owned()
    } else {
        bail!(
            "{INSTRUCTION_KEY} names {rel}, which does not exist at {}",
            path.display()
        );
    };
    Ok(text.trim_end().to_owned())
}

/// `sections` with the instruction as a closing section named `name`, unless `with_instruction`
/// would leave the rendered prompt unchanged. The instruction rides in the sections, not in a
/// rendered string, so the run's prompt receipt hashes the text the model is sent.
pub fn with_section(mut sections: PromptSections, name: &'static str, instruction: &str) -> PromptSections {
    let rendered = sections.render();
    if with_instruction(&rendered, instruction) != rendered {
        sections.0.push(Section {
            name,
            text: instruction.to_owned(),
        });
    }
    sections
}

/// `system` with exactly one copy of `instruction` as its own block, separated by a blank line.
pub fn with_instruction(system: &str, instruction: &str) -> String {
    if instruction.is_empty() || carries_block(system, instruction) {
        return system.to_owned();
    }
    let system = system.trim_end();
    if system.is_empty() {
        instruction.to_owned()
    } else {
        format!("{system}\n\n{instruction}")
    }
}

/// Whether `block` already stands in `text` as its own section: bounded on the left by the text's
/// start or a blank line, on the right by its end or a blank line. A shorter match inside a longer
/// section is not the block, so an append cannot stack a second copy.
fn carries_block(text: &str, block: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = text[from..].find(block) {
        let start = from + rel;
        let end = start + block.len();
        let open = start == 0 || text[..start].ends_with("\n\n");
        let close = end == text.len() || text[end..].starts_with("\n\n");
        if open && close {
            return true;
        }
        from = end;
    }
    false
}
