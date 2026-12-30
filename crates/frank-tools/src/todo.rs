//! The `todo` tool: a phased checklist the model keeps through one run. Port of a reference harness's
//! `tools/todo.ts` at 4a780a40cd. The ops, the error strings and the summary text
//! are the reference harness's.
//!
//! Port: `inferTodoOp` as `resolved_op`, decided inside `run` from the chat's own list, so a call with no `op` still
//! runs when its payload is unambiguous.
//! The list is rebuilt on resume from the newest committed todo result on the session branch
//! (`latest_phases`), so it survives a restart and compaction. When the branch holds none, it opens
//! on the sidecar beside the session file (`resume_into`): the list a new standing root chat took from
//! the shared file, or the one a fork wrote for its child.
//! Cut: the chat card (U4).
//! Cut: the `/todo` command, the Markdown round trip, and the `completedTasks` detail.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{AssistantContent, JsonObject, Message, TextContent, Tool, UserContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use frank_session::session::todo::{Fold, TodoList, TodoStore, find_task, is_closed, is_open, phase_index, workspace_path};
use frank_tool_api::todo::{TodoItem, TodoPhase, TodoStatus, phases_in};
use TodoStatus::{Abandoned, Blocked, Completed, InProgress, Pending};
use frank_fmt::text::fill;
use frank_panel_wire::{TodoItemStatus, TodoItemView, TodoPhaseView};
use frank_tool_api::text::TodoText;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("todo");

/// The `task` argument key and text placeholder: a todo's task, not the seat of that name.
const TASK: &str = "task";

use crate::env::{Entry, Env};
use frank_tool_api::api::{Card, CardBody, ToolDefinition, ToolEntry};

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card {
        args: Some(card_args),
        body: Some(card_body),
        header: Some(card_header),
    },
};

/// Mounted only on a standing root run: the agent-dir root store this tool also writes. A lane and
/// an ordinary root chat mount none (see `TodoList::is_lane` and `SessionHost::build`).
pub struct RootTodoStore(pub PathBuf);

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    // The workspace file belongs to a run that keeps a session in the project and is
    // no print run: a print run never writes it even with a session file, and a
    // `--no-session` run has no session file to keep one beside.
    let persist_workspace = env.host.handles.get::<PrintRun>().is_none()
        && env
            .host
            .services
            .session
            .as_ref()
            .is_some_and(|session| session.borrow().path().is_some());
    Ok(Some(ToolDefinition {
        tool: Box::new(
            TodoTool::with_phases(
                env.host.services.todo.clone(),
                &env.text.tools.todo,
                env.cwd.to_path_buf(),
            )
            .with_persist_workspace(persist_workspace)
            .with_root_store(
                env.host
                    .handles
                    .get::<RootTodoStore>()
                    .filter(|_| env.host.handles.get::<PrintRun>().is_none())
                    .map(|store| store.0.clone()),
            ),
        ),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

/// Whether a run is a text print run: the marker a session host puts on its handles so the
/// `todo` tool of a print run never writes the workspace todo store, whose edits would
/// overwrite the root chat's checklist even when the print run kept a session file.
/// An interactive run mounts none; the handle stays absent there.
pub struct PrintRun;

pub const PROMPT_SNIPPET: &str = "Track progress with a structured todo list";

const DESCRIPTION: &str = "Track the run's phased checklist, one op per call. Never send `todo` as a response's only call (it wastes a round trip); send it with your next real tool call. Before work, `init` for 3+ steps, a requested task set or new instructions; `append` adds to a list with open items. List EVERY user task (phased, numbered or bulleted); never omit one. Mark each `done` in the same response as your next real tool call, in phase order. `drop` only what turned out not to be needed, with a `reason`: main already has it, the brief gives another way, it was your own extra idea, or a reviewer left it optional. Work the brief asks for is finished, or the job hands in `BLOCKED`. `append` new work as you find it. `task` is the verbatim text, never an index or ID; keep names unique and stable; if the text is lost, `view`, never guess. Op rules: `docs://docs/tools.md#todo`.";

/// The reminder a failed `todo` call returns. The old tree kept it as `assets/prompts/todo_error_reminder.md`,
/// which this repository does not ship; the text is carried here verbatim.
const ERROR_REMINDER: &str = "<system-reminder>\ntodo failed, so todo progress is not visible to the user.\nFailure: {error}\nFix the todo payload and call todo again before continuing.\n</system-reminder>\n";

macro_rules! todo_ops {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum TodoOp {
            $($variant),+
        }

        impl TodoOp {
            /// Every op, in declaration order: the schema's `op` enum reads it.
            const ALL: &'static [TodoOp] = &[$(TodoOp::$variant),+];
        }
    };
}

todo_ops!(Init, Start, Done, Rm, Drop, Block, Unblock, Append, View);

#[derive(Deserialize)]
struct InitEntry {
    phase: String,
    items: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoParams {
    op: Option<TodoOp>,
    list: Option<Vec<InitEntry>>,
    task: Option<String>,
    phase: Option<String>,
    items: Option<Vec<String>>,
    reason: Option<String>,
}

pub struct TodoTool {
    definition: Tool,
    phases: TodoList,
    text: TodoText,
    workspace: PathBuf,
    /// Agent-dir root store written beside the workspace write on an applied mutating op; `None` for lanes and ordinary root chats, which never read or write the root list.
    root_store: Option<PathBuf>,
    /// Whether a change writes the workspace todo file. A print or `--no-session` run is
    /// ephemeral: its list lives only in the run, so it neither inherits nor overwrites the
    /// project's `<cwd>/.frank/todo.json`.
    persist_workspace: bool,
    /// Held from reading the list until its change is on disk, so changes are saved in call order.
    turn: Arc<Mutex<()>>,
}

impl TodoTool {
    /// A tool whose list starts as `phases`: the list a resumed session's branch committed. Each change is also written to the workspace todo file under `workspace`.
    pub fn with_phases(phases: TodoList, text: &TodoText, workspace: PathBuf) -> Self {
        Self {
            definition: Tool {
                name: NAME.as_str().to_owned(),
                description: DESCRIPTION.to_owned(),
                parameters: parameters(),
            },
            phases,
            text: text.clone(),
            workspace,
            root_store: None,
            persist_workspace: true,
            turn: Arc::default(),
        }
    }

    /// Sets the root store also written on an applied mutating op; `Some` only on a standing root run (see [`RootTodoStore`]).
    pub fn with_root_store(mut self, root_store: Option<PathBuf>) -> Self { self.root_store = root_store; self }

    /// Sets whether a change writes the workspace todo file; an ephemeral print or `--no-session` run passes `false`.
    pub fn with_persist_workspace(mut self, persist: bool) -> Self { self.persist_workspace = persist; self }

    async fn run(&self, args: &JsonObject) -> AgentToolResult {
        let params = match call_params(args) {
            Ok(params) => params,
            Err(error) => {
                let error = error.to_string();
                let text = fill(&self.text.invalid_args, &[("error", &error)]);
                return todo_result(text, None, Some(error.as_str()));
            }
        };
        // The op applies to this chat's own list, so a `view` or an unchanged list touches no
        // file; the one exception is a root `init`, which still replaces the shared list when it
        // repeats the chat's own. A change is published before the list takes it: a root chat folds
        // it into the shared root store (and the workspace file), a lane writes the workspace file.
        // A failed publish changes nothing.
        let call_task = params.task.clone();
        let call_phase = params.phase.clone();
        let call_items = params.items.clone().unwrap_or_default();
        let turn = Arc::clone(&self.turn).lock_owned().await;
        let before = self.phases.phases();
        let mut phases = before.clone();
        let mut errors: Vec<String> = Vec::new();
        let op = resolved_op(params.op, &params, &before);
        let inferred_phase =
            if op == Some(TodoOp::Append) && non_empty(call_phase.as_deref()).is_none() {
                inferred_append_phase(&before)
            } else {
                None
            };
        match op {
            Some(TodoOp::View) => {}
            Some(resolved) => {
                let mut draft = before.clone();
                let concrete = TodoParams { op: Some(resolved), list: params.list, task: params.task, phase: params.phase.filter(|phase| !phase.is_empty()).or_else(|| inferred_phase.clone()), items: params.items, reason: params.reason };
                apply_entry(&mut draft, concrete, self.phases.is_lane(), &mut errors, &self.text);
                normalize_in_progress(&mut draft);
                let root_init = resolved == TodoOp::Init && self.root_store.is_some();
                if errors.is_empty() && (draft != before || root_init) {
                    let workspace = self.persist_workspace.then(|| workspace_path(&self.workspace));
                    let root = self.root_store.clone();
                    let (list, old) = (self.phases.clone(), before.clone());
                    let fold = match resolved {
                        TodoOp::Init => Fold::Replace,
                        TodoOp::Rm => Fold::Remove,
                        _ => Fold::Change,
                    };
                    // The blocking task owns the turn and updates the list itself: a dropped
                    // call neither lets a later save overtake this one nor leaves the list
                    // behind the file.
                    let published = tokio::task::spawn_blocking(move || -> Result<TodoStore> {
                        let _turn = turn;
                        let store = TodoStore::new(draft);
                        match &root {
                            Some(root) => TodoStore::fold_file(root, workspace.as_deref(), &old, store.phases(), fold, &list)?,
                            None => {
                                if let Some(file) = &workspace {
                                    store.save_file(file)?;
                                }
                            }
                        }
                        list.replace(store.phases().to_vec());
                        Ok(store)
                    })
                    .await;
                    match published.map_err(anyhow::Error::from).and_then(|saved| saved) {
                        Ok(store) => phases = store.phases().to_vec(),
                        Err(error) => errors.push(format!("{error:#}")),
                    }
                }
            }
            None => errors.push(fill(&self.text.invalid_args, &[("error", "missing op")])),
        }
        let failure = (!errors.is_empty()).then(|| errors.join("; "));
        let call = AckCall {
            op,
            task: call_task,
            phase: call_phase.filter(|phase| !phase.is_empty()).or_else(|| inferred_phase.clone()),
            inferred_phase,
            items: call_items,
        };
        let kept = kept_by_rm(&phases, &call);
        let text = match op.and_then(|resolved| ack_state(resolved, kept, &self.text)) {
            Some(state) if failure.is_none() => ack_line(&before, &phases, &call, state, &self.text),
            _ => format_summary(&phases, failure.as_deref(), op == Some(TodoOp::View), &self.text),
        };
        todo_result(text, Some(json!({ "op": op, "phases": &phases, "changed": changed_tasks(&before, &phases) })), failure.as_deref())
    }
}

/// The header argument of a `todo` card: the op, then the task or phase it names.
/// Source: a reference harness's todo.ts renderCall at a pinned commit (label plus action).
pub fn card_args(args: &JsonObject) -> Option<String> {
    let op = args.get("op")?.as_str()?;
    let target = [TASK, "phase"]
        .iter()
        .find_map(|key| args.get(*key)?.as_str())
        .filter(|target| !target.is_empty());
    Some(match target {
        Some(target) => format!("{op} {target}"),
        None => op.to_owned(),
    })
}

/// The card body: the phases the result's `details` carry, for the painter to draw as rows. Each
/// phase keeps its name and each task its status and blocker, so a task text that holds a marker
/// or a newline cannot be read as another task's status.
/// Source: a reference harness's tools/todo.ts at a pinned commit `phasesToMarkdown` (the phase list) and
/// `packages/tui/src/tools/todo.ts` (the statuses and the blocked reason).
pub fn card_body(details: Option<&Value>) -> Option<CardBody> {
    let phases = phases_in(details)?;
    let changed: Vec<(usize, usize)> = details?
        .get("changed")
        .and_then(Value::as_array)
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|pair| {
                    let pair = pair.as_array()?;
                    Some((
                        usize::try_from(pair.first()?.as_u64()?).ok()?,
                        usize::try_from(pair.get(1)?.as_u64()?).ok()?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let total: usize = phases.iter().map(|phase| phase.tasks.len()).sum();
    if changed.is_empty() || changed.len() >= total {
        return Some(CardBody::Todo(phases));
    }
    let touched = phases
        .into_iter()
        .enumerate()
        .filter_map(|(p, phase)| {
            let tasks: Vec<TodoItem> = phase
                .tasks
                .into_iter()
                .enumerate()
                .filter(|(t, _)| changed.contains(&(p, *t)))
                .map(|(_, task)| task)
                .collect();
            (!tasks.is_empty()).then_some(TodoPhase {
                name: phase.name,
                tasks,
            })
        })
        .collect();
    Some(CardBody::Todo(touched))
}

/// The `[phase, task]` positions in `after` whose task is not in `before`, which are the tasks a
/// call added or moved to another status. A call that only removes tasks changes none.
fn changed_tasks(before: &[TodoPhase], after: &[TodoPhase]) -> Vec<[usize; 2]> {
    let mut changed = Vec::new();
    for (p, phase) in after.iter().enumerate() {
        for (t, task) in phase.tasks.iter().enumerate() {
            let known = before
                .iter()
                .any(|old| old.name == phase.name && old.tasks.contains(task));
            if !known {
                changed.push([p, t]);
            }
        }
    }
    changed
}

/// The header a `todo` card shows once its result settles: the task count across all phases.
/// Old Frank's whole header is `format!("Todo {} tasks", rows.len())` (`tool_card.rs:340-342`). The painter draws the kind label `Todo` before this count, so only the count is returned.
pub fn card_header(details: Option<&Value>) -> Option<String> {
    let phases = phases_in(details)?;
    let tasks: usize = phases.iter().map(|phase| phase.tasks.len()).sum();
    Some(format!("{tasks} tasks"))
}

impl AgentTool for TodoTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move { Ok(self.run(args).await) })
    }
}

fn todo_result(mut text: String, details: Option<Value>, failure: Option<&str>) -> AgentToolResult {
    if let Some(error) = failure {
        text.push_str("\n\n");
        text.push_str(&error_reminder(error));
    }
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details,
        is_error: failure.is_some(),
        terminate: false,
    }
}

fn error_reminder(error: &str) -> String {
    fill(ERROR_REMINDER.trim_end(), &[("error", error)])
}

/// What a mutating op named, captured before `apply_entry` consumes its params.
struct AckCall {
    op: Option<TodoOp>,
    task: Option<String>,
    phase: Option<String>,
    inferred_phase: Option<String>,
    items: Vec<String>,
}

/// The one-line result of a successful mutating op: the target, the state the op sets, then the
/// open and done counts over the list after the op.
fn ack_line(
    before: &[TodoPhase],
    phases: &[TodoPhase],
    call: &AckCall,
    state: &str,
    text: &TodoText,
) -> String {
    let all = || phases.iter().flat_map(|phase| phase.tasks.iter());
    let total = all().count().to_string();
    let open = all().filter(|task| is_open(task.status)).count().to_string();
    let done = all().filter(|task| is_closed(task.status)).count().to_string();
    let target = ack_target(before, phases, call, text);
    fill(
        &text.ack,
        &[
            ("target", &target),
            ("state", state),
            ("open", &open),
            ("done", &done),
            ("total", &total),
        ],
    )
}

/// How many of the tasks an `rm` named are still listed: a lane's unfinished ones, which it marks dropped.
fn kept_by_rm(phases: &[TodoPhase], call: &AckCall) -> usize {
    if call.op != Some(TodoOp::Rm) {
        return 0;
    }
    match (non_empty(call.task.as_deref()), non_empty(call.phase.as_deref())) {
        (Some(task), _) => usize::from(find_task(phases, task).is_some()),
        (None, name) => phases
            .iter()
            .filter(|phase| name.is_none_or(|name| phase.name == name))
            .map(|phase| phase.tasks.len())
            .sum(),
    }
}

/// The state an ack names: the status the op sets, never a task's own. `kept` is [`kept_by_rm`]'s count.
/// `init` and `view` have no ack.
fn ack_state(op: TodoOp, kept: usize, text: &TodoText) -> Option<&str> {
    Some(match op {
        TodoOp::Append => text.ack_added.as_str(),
        TodoOp::Rm if kept == 0 => text.ack_removed.as_str(),
        TodoOp::Done => status_label(Completed, text),
        TodoOp::Rm | TodoOp::Drop => status_label(Abandoned, text),
        TodoOp::Block => status_label(Blocked, text),
        TodoOp::Unblock => status_label(Pending, text),
        TodoOp::Start => status_label(InProgress, text),
        TodoOp::Init | TodoOp::View => return None,
    })
}

/// The target an ack names: the task the op named, the one appended item, or a count. The count is
/// the tasks `rm` marked dropped or, with none, removed, or else the tasks the op changed, over a phase
/// or the whole list.
fn ack_target(before: &[TodoPhase], phases: &[TodoPhase], call: &AckCall, text: &TodoText) -> String {
    let total = |list: &[TodoPhase]| list.iter().map(|phase| phase.tasks.len()).sum::<usize>();
    let count = if call.op == Some(TodoOp::Rm) {
        match kept_by_rm(phases, call) {
            0 => total(before) - total(phases),
            kept => kept,
        }
    } else {
        // A phase op counts only its phase: normalizing the in-progress task can promote one
        // outside it.
        let changed = changed_tasks(before, phases);
        match (non_empty(call.task.as_deref()), non_empty(call.phase.as_deref())) {
            (None, Some(name)) => changed.iter().filter(|[p, _]| phases[*p].name == name).count(),
            _ => changed.len(),
        }
    };
    match (call.op, non_empty(call.task.as_deref())) {
        (Some(TodoOp::Append), _) => {
            let target = match call.items.as_slice() {
                [item] => item.clone(),
                _ => fill(&text.ack_all, &[("count", &count.to_string())]),
            };
            match call.inferred_phase.as_deref() {
                Some(name) => format!("{target} (phase {name})"),
                None => target,
            }
        },
        (_, Some(task)) => task.to_owned(),
        (_, None) => match non_empty(call.phase.as_deref()) {
            Some(name) => fill(&text.ack_phase, &[("count", &count.to_string()), ("phase", name)]),
            None => fill(&text.ack_all, &[("count", &count.to_string())]),
        },
    }
}

/// Loads `list` for a session build. A chat's own list is what its branch committed, even an empty
/// one, else its sidecar. A chat with neither takes the shared files (agent-dir root, then
/// workspace) once. Only a standing root chat passes `root` and `workspace`: it records what it took
/// in its sidecar, empty included, so no later build or reopen reads them again and takes another
/// chat's items. An ordinary chat passes neither and starts empty. A shared file that fails to load
/// records nothing, so the next open reads it again. A standing root chat's first build also notes
/// what the shared list held, even when its own list wins, so an `init` replaces those items and no
/// later one.
pub fn resume_into(list: &TodoList, committed: Option<Vec<TodoPhase>>, session: Option<&Path>, workspace: Option<&Path>, root: Option<&Path>) {
    let carried = list.mark_loaded() && root.is_some();
    let mut unread = false;
    let mut load = |path: &Path| TodoStore::load_file(path).inspect_err(|_| unread = true).ok().flatten();
    let shared = root.filter(|_| !carried).and_then(&mut load);
    if let Some(store) = &shared { list.mark_seen(store); }
    let own = committed.or_else(|| session.and_then(|path| TodoStore::load_from(path).ok().flatten()).map(|store| store.phases().to_vec()));
    let phases = match own {
        Some(phases) => phases,
        None if carried => return,
        None => {
            let taken = shared.or_else(|| workspace.and_then(|workspace| load(&workspace_path(workspace)))).map(|store| store.phases().to_vec()).unwrap_or_default();
            if root.is_some()
                && !unread
                && let Some(path) = session
                && let Err(error) = TodoStore::new(taken.clone()).save_to(path)
            {
                eprintln!("frank: warning: {error:#}");
            }
            taken
        }
    };
    list.replace(phases);
}

/// The list a fork opens with, for its sidecar: what its own branch committed, else what the
/// parent's sidecar holds (the list the parent took from the shared files). `None` when neither
/// holds one.
pub fn forked_list(committed: Option<Vec<TodoPhase>>, parent: Option<&Path>) -> Option<TodoStore> {
    committed.map(TodoStore::new).or_else(|| parent.and_then(|path| TodoStore::load_from(path).ok().flatten()))
}

/// The list a session branch committed: the phases of its newest todo result that is not an
/// error, not a `view` read and holds a phase list. `None` when the branch has no such result.
/// Takes the branch newest first and reads no further than that result; a read error before it is
/// returned.
pub fn latest_phases<M: std::borrow::Borrow<Message>, E>(
    newest_first: impl Iterator<Item = Result<M, E>>,
) -> Result<Option<Vec<TodoPhase>>, E> {
    for message in newest_first {
        if let Message::ToolResult(result) = std::borrow::Borrow::borrow(&message?)
            && result.tool_name == NAME.as_str()
            && !result.is_error
            && let Some(phases) = committed_phases(result.details.as_ref())
        {
            return Ok(Some(phases));
        }
    }
    Ok(None)
}

/// The committed list kept to the tasks this chat's own `todo` calls named: the items of its
/// `append` calls and the items of its `init` lists. A standing chat's shared list carries other
/// chats' tasks, so a chat that stops sharing it keeps only its own. Walks the whole branch and
/// returns a read error the way `latest_phases` does; phases left empty are dropped.
pub fn own_phases<M: std::borrow::Borrow<Message>, E>(
    committed: Vec<TodoPhase>,
    newest_first: impl Iterator<Item = Result<M, E>>,
) -> Result<Vec<TodoPhase>, E> {
    let mut named = HashSet::new();
    // Newest first, so a call's result is seen before the call itself. A call whose result is an
    // error was refused by the live apply, so it names nothing.
    let mut refused = HashSet::new();
    for message in newest_first {
        let message = message?;
        match std::borrow::Borrow::borrow(&message) {
            Message::ToolResult(result) if result.is_error => {
                refused.insert(result.tool_call_id.clone());
            }
            Message::Assistant(reply) => {
                for block in &reply.content {
                    if let AssistantContent::ToolCall(call) = block
                        && call.name == NAME.as_str()
                        && !refused.contains(&call.id)
                        && let Ok(params) = call_params(&call.arguments)
                    {
                        named.extend(params.items.into_iter().flatten());
                        named.extend(params.list.into_iter().flatten().flat_map(|entry| entry.items));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(committed
        .into_iter()
        .filter_map(|mut phase| {
            phase.tasks.retain(|task| named.contains(&task.content));
            (!phase.tasks.is_empty()).then_some(phase)
        })
        .collect())
}

/// The phases a todo result's details commit, or `None` for a `view` read or details without a
/// phase list.
fn committed_phases(details: Option<&Value>) -> Option<Vec<TodoPhase>> {
    if details?.get("op").and_then(Value::as_str) == Some("view") {
        return None;
    }
    phases_in(details)
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "op": {
                "type": "string",
                "enum": TodoOp::ALL.iter().map(|op| json!(op)).collect::<Vec<Value>>()
            },
            "list": {"type": "array", "items": {"type": "object", "properties": {"phase": {"type": "string"}, "items": {"type": "array", "items": {"type": "string"}, "minItems": 1}}, "required": ["phase", "items"]}},
            "task": {"type": "string"},
            "phase": {"type": "string"},
            "items": {
                "type": "array",
                "items": {"type": "string"}
            },
            "reason": {"type": "string"}
        }
    })
}

/// Resolves a missing `op` from an unambiguous payload: `list` means init; `items` with a `phase` means append; bare `items` means init only against an empty list. The list it reads is the chat's own, the one applied to.
fn resolved_op(given: Option<TodoOp>, params: &TodoParams, phases: &[TodoPhase]) -> Option<TodoOp> {
    if given.is_some() { return given; }
    let filled = |present: &Option<Vec<String>>| present.as_ref().is_some_and(|items| !items.is_empty());
    if params.list.as_ref().is_some_and(|list| !list.is_empty()) { return Some(TodoOp::Init); }
    if filled(&params.items) {
        if params.phase.as_deref().is_some_and(|phase| !phase.is_empty()) { return Some(TodoOp::Append); }
        if phases.is_empty() { return Some(TodoOp::Init); }
    }
    None
}

/// Applies one op to `phases`. `lane` is whether the list is a lane's, whose hand-in owes what it skipped.
fn apply_entry(
    phases: &mut Vec<TodoPhase>,
    params: TodoParams,
    lane: bool,
    errors: &mut Vec<String>,
    text: &TodoText,
) {
    let op = params.op.unwrap_or(TodoOp::View);
    match op {
        TodoOp::Init => {
            let mut next = init_phases(params, errors, text);
            if lane {
                carry_left_out(&mut next, phases, text);
            }
            *phases = next;
        }
        TodoOp::Start => {
            if let Some((p, t)) = resolve_task(phases, params.task.as_deref(), errors, text) {
                for task in all_tasks_mut(phases) {
                    if task.status == InProgress {
                        task.status = Pending;
                    }
                }
                phases[p].tasks[t].status = InProgress;
            }
        }
        TodoOp::Done => {
            for (p, t) in task_targets(phases, &params, errors, text) {
                phases[p].tasks[t].status = Completed;
            }
        }
        TodoOp::Drop => {
            // The reason rides on the item as a block's does, so the hand-in note can name it; a drop
            // with none clears any older blocker on the item.
            let reason = reason_note(&params);
            let one = non_empty(params.task.as_deref()).is_some();
            for (p, t) in task_targets(phases, &params, errors, text) {
                let task = &mut phases[p].tasks[t];
                // A lane's hand-in owes what it dropped, so dropping a whole phase leaves its finished work done.
                if lane && !one && task.status == Completed {
                    continue;
                }
                task.status = Abandoned;
                task.blocker = reason.clone();
            }
        }
        TodoOp::Block => {
            if !has_target(&params) {
                errors.push(text.block_target.clone());
                return;
            }
            let reason = reason_note(&params);
            for (p, t) in task_targets(phases, &params, errors, text) {
                let task = &mut phases[p].tasks[t];
                // Completed and dropped work stays closed; a blocked task may get a new note.
                if matches!(task.status, Pending | InProgress | Blocked) {
                    task.status = Blocked;
                    task.blocker = reason.clone();
                } else if non_empty(params.task.as_deref()).is_some() {
                    errors.push(wrong_status("block", task, text));
                }
            }
        }
        TodoOp::Unblock => {
            if !has_target(&params) {
                errors.push(text.unblock_target.clone());
                return;
            }
            for (p, t) in task_targets(phases, &params, errors, text) {
                let task = &mut phases[p].tasks[t];
                if task.status == Blocked {
                    task.status = Pending;
                    task.blocker = None;
                } else if non_empty(params.task.as_deref()).is_some() {
                    errors.push(wrong_status("unblock", task, text));
                }
            }
        }
        TodoOp::Rm => {
            let reason = reason_note(&params);
            // From the end, so a removal leaves the positions still to come in place.
            for (p, t) in task_targets(phases, &params, errors, text).into_iter().rev() {
                let task = &mut phases[p].tasks[t];
                if !lane || task.status == Completed {
                    phases[p].tasks.remove(t);
                } else if task.status != Abandoned || reason.is_some() {
                    // A lane's unfinished task stays as dropped, so the hand-in still sees it. One already
                    // dropped keeps the reason it has.
                    task.status = Abandoned;
                    task.blocker = reason.clone();
                }
            }
        }
        TodoOp::Append => match &params.list {
            Some(list) => {
                for entry in list {
                    append_named(phases, &entry.phase, &entry.items, errors, text);
                }
            }
            None => append_items(phases, &params, errors, text),
        },
        TodoOp::View => {}
    }
}

fn init_phases(params: TodoParams, errors: &mut Vec<String>, text: &TodoText) -> Vec<TodoPhase> {
    // A single-phase init often arrives flattened as `{items: [...]}`; accept it as one phase.
    let list = match params.list {
        Some(list) => list,
        None => match params.items {
            Some(items) if !items.is_empty() => vec![InitEntry {
                phase: params.phase.unwrap_or_else(|| text.default_phase_name.clone()),
                items,
            }],
            _ => {
                errors.push(text.missing_list.clone());
                return Vec::new();
            }
        },
    };
    check_init_duplicates(&list, errors, text);
    list.into_iter()
        .map(|entry| TodoPhase {
            name: entry.phase,
            tasks: entry.items.iter().map(|content| pending(content)).collect(),
        })
        .collect()
}

/// A lane's new init keeps each unfinished task the new list leaves out, as abandoned with the
/// reason the hand-in names. A task the new list repeats, or one already completed, is not carried.
fn carry_left_out(next: &mut Vec<TodoPhase>, old: &[TodoPhase], text: &TodoText) {
    for phase in old {
        for task in &phase.tasks {
            if task.status == Completed || find_task(next, &task.content).is_some() {
                continue;
            }
            let blocker = if task.status == Abandoned {
                task.blocker.clone()
            } else {
                Some(text.left_out_by_new_list.clone())
            };
            let index = phase_index(next, &phase.name);
            next[index].tasks.push(TodoItem {
                content: task.content.clone(),
                status: Abandoned,
                blocker,
            });
        }
    }
}

/// Duplicate names would be unaddressable: every targeting op resolves the first match.
fn check_init_duplicates(list: &[InitEntry], errors: &mut Vec<String>, text: &TodoText) {
    let mut phase_names = HashSet::new();
    let mut task_contents = HashSet::new();
    for entry in list {
        if !phase_names.insert(entry.phase.as_str()) {
            errors.push(fill(&text.duplicate_phase, &[("phase", &entry.phase)]));
        }
        for content in &entry.items {
            if !task_contents.insert(content.as_str()) {
                errors.push(fill(&text.duplicate_task, &[("content", content)]));
            }
        }
    }
}

/// The phase an append without a name inherits: the first in-progress task's phase, else the last.
fn inferred_append_phase(phases: &[TodoPhase]) -> Option<String> {
    phases
        .iter()
        .find(|phase| phase.tasks.iter().any(|task| task.status == InProgress))
        .or_else(|| phases.last())
        .map(|phase| phase.name.clone())
}

/// The `intent` key the loop keeps in a call's transcript; `strip_intent` removes it from the arguments
/// before run, so the stored call still carries it.
const INTENT_KEY: &str = "intent";

/// Parses one `todo` call's arguments into the params both the live apply and the rebuild read: the
/// loop's `intent` is dropped, then the accepted append shapes are normalised.
fn call_params(args: &JsonObject) -> Result<TodoParams, serde_json::Error> {
    let mut args = args.clone();
    args.remove(INTENT_KEY);
    TodoParams::deserialize(Value::Object(args)).map(accept_append_task)
}

/// An `append` that names one `task` and no `items` or `list` adds that one item: the call has only that reading.
fn accept_append_task(mut params: TodoParams) -> TodoParams {
    if params.op == Some(TodoOp::Append) && params.items.is_none() && params.list.is_none() {
        params.items = non_empty(params.task.as_deref()).map(|task| vec![task.to_owned()]);
    }
    params
}

/// An `append` without a phase on an empty list goes to the default phase, as a bare `items` init does.
fn append_items(
    phases: &mut Vec<TodoPhase>,
    params: &TodoParams,
    errors: &mut Vec<String>,
    text: &TodoText,
) {
    let name = non_empty(params.phase.as_deref()).unwrap_or(text.default_phase_name.as_str());
    let Some(items) = params.items.as_deref().filter(|items| !items.is_empty()) else {
        errors.push(text.missing_items.clone());
        return;
    };
    append_named(phases, name, items, errors, text);
}

fn append_named(
    phases: &mut Vec<TodoPhase>,
    name: &str,
    items: &[String],
    errors: &mut Vec<String>,
    text: &TodoText,
) {
    // Check the whole batch first so one bad item leaves nothing half-applied.
    let mut seen = HashSet::new();
    let mut duplicate = false;
    for content in items {
        let repeated = !seen.insert(content.as_str());
        if repeated || find_task(phases, content).is_some() {
            errors.push(fill(&text.task_exists, &[("content", content)]));
            duplicate = true;
        }
    }
    if duplicate {
        return;
    }
    let index = phase_index(phases, name);
    phases[index]
        .tasks
        .extend(items.iter().map(|content| pending(content)));
}

fn pending(content: &str) -> TodoItem {
    TodoItem {
        content: content.to_owned(),
        status: Pending,
        blocker: None,
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// The reason a `block`, `drop` or `rm` call gives, collapsed to one line because a note rides on one line
/// in the summary and in the hand-in note. `None` when the call gives none.
fn reason_note(params: &TodoParams) -> Option<String> {
    params
        .reason
        .as_deref()
        .map(|reason| reason.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|reason| !reason.is_empty())
}

fn has_target(params: &TodoParams) -> bool {
    non_empty(params.task.as_deref()).is_some() || non_empty(params.phase.as_deref()).is_some()
}

fn all_tasks_mut(phases: &mut [TodoPhase]) -> impl Iterator<Item = &mut TodoItem> {
    phases.iter_mut().flat_map(|phase| phase.tasks.iter_mut())
}

fn resolve_task(
    phases: &[TodoPhase],
    content: Option<&str>,
    errors: &mut Vec<String>,
    text: &TodoText,
) -> Option<(usize, usize)> {
    let Some(content) = non_empty(content) else {
        errors.push(text.missing_task.clone());
        return None;
    };
    let hit = find_task(phases, content);
    if hit.is_none() {
        errors.push(missing_task_message(phases, content, text));
    }
    hit
}

fn missing_task_message(phases: &[TodoPhase], content: &str, text: &TodoText) -> String {
    let template = if is_task_id(content, text) {
        &text.task_not_found_id
    } else if phases.iter().all(|phase| phase.tasks.is_empty()) {
        &text.task_not_found_empty
    } else {
        &text.task_not_found
    };
    fill(template, &[("content", content)])
}

/// Matches the `task-<digits>` IDs that models invent; the list is addressed by content only.
fn is_task_id(content: &str, text: &TodoText) -> bool {
    content
        .strip_prefix(&text.task_id_prefix)
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// The refusal of an op that names one task whose status it does not apply to.
fn wrong_status(op: &str, task: &TodoItem, text: &TodoText) -> String {
    let status = status_label(task.status, text);
    fill(&text.wrong_status, &[("op", op), (TASK, &task.content), ("status", status)])
}

fn resolve_phase(
    phases: &[TodoPhase],
    name: &str,
    errors: &mut Vec<String>,
    text: &TodoText,
) -> Option<usize> {
    let found = phases.iter().position(|phase| phase.name == name);
    if found.is_none() {
        errors.push(fill(&text.phase_not_found, &[("name", name)]));
    }
    found
}

/// The tasks an op acts on: the named task, else every task in the named phase, else all tasks.
fn task_targets(
    phases: &[TodoPhase],
    params: &TodoParams,
    errors: &mut Vec<String>,
    text: &TodoText,
) -> Vec<(usize, usize)> {
    if let Some(task) = non_empty(params.task.as_deref()) {
        return resolve_task(phases, Some(task), errors, text)
            .into_iter()
            .collect();
    }
    if let Some(phase) = non_empty(params.phase.as_deref()) {
        return resolve_phase(phases, phase, errors, text)
            .into_iter()
            .flat_map(|p| (0..phases[p].tasks.len()).map(move |t| (p, t)))
            .collect();
    }
    phases
        .iter()
        .enumerate()
        .flat_map(|(p, phase)| (0..phase.tasks.len()).map(move |t| (p, t)))
        .collect()
}

/// At most one task is in progress: the first one stays and any later ones go back to pending.
/// With none in progress, the first pending task starts.
fn normalize_in_progress(phases: &mut [TodoPhase]) {
    let mut kept = false;
    for task in all_tasks_mut(phases) {
        if task.status == InProgress {
            if kept {
                task.status = Pending;
            } else {
                kept = true;
            }
        }
    }
    if kept {
        return;
    }
    if let Some(task) = all_tasks_mut(phases).find(|task| task.status == Pending) {
        task.status = InProgress;
    }
}

fn status_label(status: TodoStatus, text: &TodoText) -> &str {
    match status {
        Pending => &text.status_pending,
        InProgress => &text.status_in_progress,
        Completed => &text.status_completed,
        Abandoned => &text.status_abandoned,
        Blocked => &text.status_blocked,
    }
}

fn format_summary(
    phases: &[TodoPhase],
    failure: Option<&str>,
    read_only: bool,
    text: &TodoText,
) -> String {
    let total: usize = phases.iter().map(|phase| phase.tasks.len()).sum();
    let error_line = failure.map(|failure| fill(&text.errors_prefix, &[("errors", failure)]));
    if total == 0 {
        return error_line.unwrap_or_else(|| {
            if read_only {
                text.empty_list.clone()
            } else {
                text.cleared_list.clone()
            }
        });
    }

    let mut lines: Vec<String> = error_line.into_iter().collect();
    let remaining: Vec<(&TodoItem, &str)> = phases
        .iter()
        .flat_map(|phase| {
            phase
                .tasks
                .iter()
                .filter(|task| is_open(task.status))
                .map(move |task| (task, phase.name.as_str()))
        })
        .collect();
    if remaining.is_empty() {
        lines.push(text.remaining_none.clone());
    } else {
        lines.push(fill(
            &text.remaining_header,
            &[("count", &remaining.len().to_string())],
        ));
        for (task, phase) in &remaining {
            lines.push(fill(
                &text.remaining_row,
                &[
                    ("content", &task.content),
                    ("status", status_label(task.status, text)),
                    ("phase", phase),
                ],
            ));
        }
    }

    let all_tasks = || phases.iter().flat_map(|phase| phase.tasks.iter());
    let closed_all = all_tasks().filter(|task| is_closed(task.status)).count();
    let blocked_all = all_tasks().filter(|task| task.status == Blocked).count();
    let blocked = if blocked_all > 0 {
        fill(&text.blocked_count, &[("count", &blocked_all.to_string())])
    } else {
        String::new()
    };
    lines.push(fill(
        &text.overall,
        &[
            ("done", &closed_all.to_string()),
            ("total", &total.to_string()),
            ("open", &remaining.len().to_string()),
            ("blocked", &blocked),
        ],
    ));

    // The active phase is the earliest one still holding open work.
    let current_idx = phases
        .iter()
        .position(|phase| phase.tasks.iter().any(|task| is_open(task.status)))
        .unwrap_or(phases.len() - 1);
    let current = &phases[current_idx];
    let done = current.tasks.iter().filter(|task| is_closed(task.status)).count();
    let worked_ahead = phases
        .iter()
        .enumerate()
        .any(|(idx, phase)| idx > current_idx && phase.tasks.iter().any(|task| is_closed(task.status)));
    let ahead_note = if worked_ahead {
        text.ahead_note.as_str()
    } else {
        "."
    };
    lines.push(fill(
        &text.active_phase,
        &[
            ("index", &(current_idx + 1).to_string()),
            ("count", &phases.len().to_string()),
            ("name", &current.name),
            ("done", &done.to_string()),
            ("total", &current.tasks.len().to_string()),
            ("ahead", ahead_note),
        ],
    ));

    for phase in phases {
        lines.push(fill(&text.phase_row, &[("name", &phase.name)]));
        for task in &phase.tasks {
            let checkbox = if task.status == Completed {
                text.checkbox_done.as_str()
            } else {
                text.checkbox_open.as_str()
            };
            let tag = match (task.status, &task.blocker) {
                (InProgress, _) => text.in_progress_tag.clone(),
                (Abandoned, _) => text.dropped_tag.clone(),
                (Blocked, Some(reason)) => fill(&text.blocked_reason_tag, &[("reason", reason)]),
                (Blocked, None) => text.blocked_tag.clone(),
                _ => String::new(),
            };
            lines.push(fill(
                &text.summary_row,
                &[("checkbox", checkbox), ("content", &task.content), ("tag", &tag)],
            ));
        }
    }
    lines.join("\n")
}

pub fn phase_views(phases: &[TodoPhase]) -> Vec<TodoPhaseView> {
    let views: Vec<TodoPhaseView> = phases
        .iter()
        .filter(|phase| !phase.tasks.is_empty())
        .map(|phase| TodoPhaseView {
            phase: phase.name.clone(),
            items: phase
                .tasks
                .iter()
                .map(|item| TodoItemView {
                    text: item.content.clone(),
                    status: todo_status(item.status),
                    // Only a blocked item's blocker reaches the panel; once it moves on, the text is stale.
                    blocker: match item.status {
                        TodoStatus::Blocked => item.blocker.clone(),
                        _ => None,
                    },
                })
                .collect(),
        })
        .collect();
    views
}

fn todo_status(status: TodoStatus) -> TodoItemStatus {
    match status {
        TodoStatus::Pending => TodoItemStatus::Pending,
        TodoStatus::InProgress => TodoItemStatus::InProgress,
        TodoStatus::Completed => TodoItemStatus::Completed,
        TodoStatus::Abandoned => TodoItemStatus::Abandoned,
        TodoStatus::Blocked => TodoItemStatus::Blocked,
    }
}
