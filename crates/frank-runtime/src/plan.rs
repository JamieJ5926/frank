//! Plan mode: the read-only tool set and the instruction block that asks for a plan instead of an
//! edit. The live on/off state and the reinstall it forces live on `Chat` in `runtime`.
//! Separately, the chat's finish plan is its todo list, worked through by daemon ask rounds.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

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
}

/// The finish plan in list order within each group. The mark also sees moves between phases.
#[derive(Debug, Default)]
pub struct PlanState {
    pub free: Vec<String>,
    pub running: Vec<String>,
    pub waiting: Vec<(String, Option<String>)>,
    pub blocked_other: Vec<(String, Option<String>)>,
    pub done: usize,
    pub mark: String,
}

impl PlanState {
    pub fn of(phases: &[TodoPhase]) -> Result<Self> {
        let mut state = Self {
            mark: serde_json::to_string(phases).context("todo phases to JSON")?,
            ..Self::default()
        };
        for item in phases.iter().flat_map(|phase| &phase.tasks) {
            match item_state(item) {
                ItemState::Free => state.free.push(item.content.clone()),
                ItemState::Running => state.running.push(item.content.clone()),
                ItemState::WaitingOnUser => {
                    state.waiting.push((item.content.clone(), item.blocker.clone()));
                }
                ItemState::BlockedOther => {
                    state.blocked_other.push((item.content.clone(), item.blocker.clone()));
                }
                ItemState::Done => state.done += 1,
            }
        }
        Ok(state)
    }

    /// An in-progress mark alone is not evidence that anyone is still working.
    pub fn starts_round(&self, running_work: usize, claimed: &Option<String>) -> bool {
        !self.free.is_empty()
            || !self.blocked_other.is_empty()
            || (!self.running.is_empty()
                && (running_work == 0
                    || self.running.iter().any(|item| claimed.as_deref() != Some(item.as_str()))))
    }

    /// Only done items and items waiting on the user may remain.
    pub fn exit_met(&self) -> bool {
        self.free.is_empty() && self.running.is_empty() && self.blocked_other.is_empty()
    }

    pub fn has_items(&self) -> bool {
        !self.exit_met() || !self.waiting.is_empty() || self.done > 0
    }

    /// A job's display line changes with elapsed time. Only its identity counts toward the mark.
    pub fn mark_with(&self, work: &[PlanWork]) -> String {
        let mut keys: Vec<_> = work.iter().map(|w| w.key.as_str()).collect();
        keys.sort_unstable();
        format!("{}\n{keys:?}", self.mark)
    }
}

/// The current list and outstanding work for one daemon round.
pub fn round_block(
    state: &PlanState,
    work: &[PlanWork],
    stalled: bool,
    claimed: &Option<String>,
) -> String {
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
        .chain(work.iter().map(|w| &w.name))
    {
        text.push_str("\n- ");
        text.push_str(item);
    }
    text.push_str("\n\nWaiting on the user (do not start):");
    append_blocked(&mut text, &state.waiting);
    text.push_str("\n\nKeep this list true as you work: mark an item in_progress when you start it, completed when it is done with its proof, and blocked with the blocker `Waiting on the user: <question>` when it waits on the user. This list is the chat's exit condition: the plan rests only when every item is done or waiting on the user.");
    if stalled {
        let names = work.iter().map(|w| w.name.as_str())
            .chain(state.running.iter().map(String::as_str))
            .chain(state.blocked_other.iter().map(|(item, _)| item.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        if !names.is_empty() {
            text.push_str(&format!("\n\nNo progress for 15 minutes from: {names}. Check on it this round: stop it or fix it, or mark its item waiting on the user with the question. Do not repeat its failing command. This is said once for this standstill."));
        }
    }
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
