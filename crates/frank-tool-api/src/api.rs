//! The tools' shared contracts. The vocabulary the tools hand the services that run beside
//! them lives here: the branch mark the context tools and the chat share, the history scope, and
//! the read scope. So does the registry's contract: a tool file declares one `ENTRY`, whose
//! `build` turns the run's `ToolEnv` into a definition, or `None` when the run does not offer the
//! tool. The run's settings and services are type parameters: the crate that builds a run
//! supplies them, so this file names no settings, session or tool type.

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use frank_config::text::TextTable;
use frank_fmt::truncate::ToolLimits;
use frank_fs::path_utils::resolve_under;
use frank_registry::Keyed;
use frank_sandbox::Sandbox;
use frank_tool_trait::types::AgentTool;
use frank_types::{JsonObject, ToolName};

use crate::dispatch::ToolFilter;
use crate::todo::TodoPhase;

/// What a context tool queued for the runtime to apply once the turn's tool traffic finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextRequest {
    /// Return the conversation to the branch point a checkpoint marked, keeping `report` as what
    /// the exploration learned. `None` is the root of the session.
    Rewind {
        parent: Option<String>,
        report: String,
    },
    /// Continue in a fresh context from a handoff summary of the branch. `focus` is what the summary
    /// must keep, `None` when the call named none.
    NewContext { focus: Option<String> },
    /// Compact the session, keeping `focus` in the summary. `None` is no focus.
    Compact { focus: Option<String> },
}

/// The branch point a checkpoint marked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// The entry a rewind returns to: the parent of the checkpoint call's own message, because that
    /// message carries a call whose result the rewind drops, and a provider refuses a call with no
    /// result. `None` is the root of the session.
    pub parent: Option<String>,
    pub label: String,
    pub started_at: String,
}

#[derive(Default)]
struct MarkState {
    checkpoint: Option<Checkpoint>,
    request: Option<ContextRequest>,
}

/// The active checkpoint and the queued request. The context tools and the chat share one,
/// so a tool call marks the branch point the chat's next turn rewinds to.
#[derive(Clone, Default)]
pub struct BranchMark {
    state: Rc<RefCell<MarkState>>,
}

impl BranchMark {
    /// The checkpoint awaiting its rewind.
    pub fn checkpoint(&self) -> Option<Checkpoint> {
        self.state.borrow().checkpoint.clone()
    }

    /// Marks `checkpoint`. A session returns to one branch point at a time.
    pub fn mark(&self, checkpoint: Checkpoint) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if state.checkpoint.is_some() {
            bail!("Checkpoint already active.");
        }
        state.checkpoint = Some(checkpoint);
        Ok(())
    }

    /// Drops the active checkpoint, after the rewind that spent it.
    pub fn clear(&self) {
        self.state.borrow_mut().checkpoint = None;
    }

    /// Queues `request` for the runtime; the latest request of a turn wins.
    pub fn request(&self, request: ContextRequest) {
        self.state.borrow_mut().request = Some(request);
    }

    /// Whether the queued request is a compaction, which stops the run before its next request.
    pub fn compact_requested(&self) -> bool {
        matches!(self.state.borrow().request, Some(ContextRequest::Compact { .. }))
    }

    /// Takes the queued request, leaving none.
    pub fn take_request(&self) -> Option<ContextRequest> {
        self.state.borrow_mut().request.take()
    }
}

/// Where `history_search` looks, and how many rows a call without `limit` returns.
#[derive(Debug, Clone)]
pub struct HistoryScope {
    pub session_dir: PathBuf,
    pub default_limit: usize,
    /// The session archive database `history_search` answers from, or `None` when
    /// `sessionSearch.enabled` is off or the path does not resolve (then the file scan answers).
    pub archive: Option<PathBuf>,
    /// `sessionSearch.archiveReadBusyTimeoutMs`: the lock wait of the archive read.
    pub archive_busy_timeout_ms: u32,
}

/// Which paths outside the cwd the `read` tool may open. Lifted from old Frank b134a9536
/// `crates/frank_tools/src/lib.rs:66-71` and `crates/frank_accept/src/main.rs:343-357`.
///
/// Reshaped for Frank's pi-shaped read: with no `readRoots` set the scope is `Anywhere`, which is
/// what pi's `read` does with an absolute path. A run that sets `readRoots` narrows the outside
/// reads to those directories, and the literal `any` restores `Anywhere`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ReadScope {
    #[default]
    Anywhere,
    Roots(Vec<PathBuf>),
}

impl ReadScope {
    /// Parse `readRoots`: an empty list or the literal `any` means anywhere, and every other entry
    /// is a directory that must exist. A relative entry resolves under `cwd`, and `~` expands to
    /// the home directory.
    pub fn parse(roots: &[String], cwd: &Path) -> Result<Self> {
        if roots.is_empty() || roots.iter().any(|root| root == "any") {
            return Ok(Self::Anywhere);
        }
        let mut resolved = Vec::with_capacity(roots.len());
        for declared in roots {
            let absolute = resolve_under(cwd, declared, "", "tools.readRoots")?;
            let canonical = absolute
                .canonicalize()
                .with_context(|| format!("read root does not exist: {}", absolute.display()))?;
            if !canonical.is_dir() {
                bail!("read root is not a directory: {}", canonical.display());
            }
            resolved.push(canonical);
        }
        Ok(Self::Roots(resolved))
    }

    /// Whether `absolute` may be opened. A path under `cwd` always may; one outside it is refused
    /// unless the scope is `Anywhere` or a root contains it.
    pub fn admit(&self, absolute: &Path, cwd: &Path) -> Result<()> {
        if contained(&resolved(cwd), &resolved(absolute)) {
            return Ok(());
        }
        match self {
            Self::Anywhere => Ok(()),
            Self::Roots(roots) => {
                let target = resolved(absolute);
                if roots.iter().any(|root| contained(&resolved(root), &target)) {
                    Ok(())
                } else {
                    bail!("read outside the read scope: {}", absolute.display())
                }
            }
        }
    }
}

/// The path with its symlinks resolved. A path that does not exist yet resolves through its
/// parent, so a read that is about to fail for a missing file still compares the directory it
/// would land in against the read roots.
fn resolved(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => match parent.canonicalize() {
            Ok(parent) => parent.join(name),
            Err(_) => path.to_path_buf(),
        },
        _ => path.to_path_buf(),
    }
}

fn contained(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// One built-in tool's registry entry, for a run whose settings are `C` and whose services are `H`.
/// `build` returns `Ok(None)` when the run does not offer the tool (its gate is closed), and `Err`
/// when the run asked for it and cannot have it.
pub struct ToolEntry<C, H> {
    pub name: ToolName,
    pub build: fn(&ToolEnv<'_, C, H>) -> Result<Option<ToolDefinition>>,
    /// Whether the tool only reads. The read-only tool set is derived from this.
    pub read_only: bool,
    pub card: Card,
}

impl<C, H> Keyed for ToolEntry<C, H> {
    fn key(&self) -> &'static str {
        self.name.as_str()
    }
}

/// How a call's arguments render on a tool's card.
pub type ArgsHook = fn(&JsonObject) -> Option<String>;
/// How a call's result renders as a card body.
pub type BodyHook = fn(Option<&serde_json::Value>) -> Option<CardBody>;
/// How a call renders as the card's header.
pub type HeaderHook = fn(Option<&serde_json::Value>) -> Option<String>;

/// How a tool's card renders. A `None` hook keeps the default rendering.
#[derive(Clone, Copy)]
pub struct Card {
    pub args: Option<ArgsHook>,
    pub body: Option<BodyHook>,
    pub header: Option<HeaderHook>,
}

impl Card {
    pub const NONE: Card = Card {
        args: None,
        body: None,
        header: None,
    };
}

/// A built-in tool and what the system prompt says about it.
pub struct ToolDefinition {
    pub tool: Box<dyn AgentTool>,
    /// One line in the prompt's tool list (pi's `promptSnippet`). A device tool's line is
    /// the only place the prompt names it. A tool the request carries a schema for is not listed.
    pub prompt_snippet: Option<&'static str>,
}

/// A tool card's body: what the card shows in place of the result text, in the shape the tool
/// produced it. The fields mirror `frank_tui_chat::chat::model::CardBody`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardBody {
    /// The result text, drawn in the tool body colour.
    Text(String),
    /// The result text with each occurrence of `needle` drawn as a match.
    Matches { text: String, needle: String },
    /// A display diff, whose `+` and `-` rows take the diff colours.
    Diff(String),
    /// The phases of a `todo` list, drawn as rows from the statuses the tool set.
    Todo(Vec<TodoPhase>),
    /// One row per child of a `task` call, each drawn with the glyph and colour its status names.
    Lanes(Vec<LaneRow>),
}

/// One child's row on a live `task` card: its state, how long it has run, the facts it draws after
/// its glyph, and the brief it was launched with. The painter owns the glyph and the colours, so a
/// row's status is never read out of text the model wrote. Mirrors
/// `frank_tui_chat::chat::model::LaneRow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRow {
    pub status: LaneStatus,
    /// Milliseconds the child has run: the painter picks the spinner frame from it.
    pub elapsed_ms: u64,
    /// The child's short name, drawn first on the row after the glyph.
    pub name: String,
    /// The facts after the name, such as `12s · generating · 4.2k tok`.
    pub lead: String,
    /// The child's brief, one entry per line, drawn under the row when the transcript is expanded.
    pub brief: Vec<String>,
    /// The row drawn in place of the brief while the card is collapsed. `None` draws nothing.
    pub hint: Option<String>,
    /// The child id a click on this row opens, the same id the child roster lists; empty opens nothing.
    pub id: String,
}

/// The four states a child's card row draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// The hosts a run mounts for the tools that own one, under the host's own type. A tool reads its
/// handle back by that type, so this contract names no leaf crate: `browser_session` asks for a
/// `BrowserHost` and only `frank-browser` names the type. A handle the run mounts nothing for is
/// absent, which is what leaves that tool out.
#[derive(Clone, Default)]
pub struct Handles(BTreeMap<TypeId, Arc<dyn Any + Send + Sync>>);

impl Handles {
    /// Mounts `handle` under its own type, replacing one already mounted.
    pub fn put<T: Any + Send + Sync>(&mut self, handle: Arc<T>) {
        self.0.insert(TypeId::of::<T>(), handle);
    }

    /// The handle of type `T`, or `None` when this run mounts none.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let handle = self.0.get(&TypeId::of::<T>())?;
        Some(
            Arc::clone(handle)
                .downcast::<T>()
                .expect("a handle is stored under its own type"),
        )
    }
}

/// What a run's tools carry in from the session they resume and the surface they answer. `window`
/// is the context window of the model the tools run under, which sets their result byte cap; `None`
/// when the row declares none. `images` says whether the active model row takes image input, so
/// `read` knows whether to attach an image block or answer with the note alone. `services` is the
/// session, inboxes and mounts the crate that builds the run supplies (`H`).
#[derive(Default)]
pub struct ToolHost<H> {
    /// The branch point `checkpoint` marks and the request `rewind`, `new_context` or `compact` queues for the
    /// chat to apply.
    pub branch: BranchMark,
    pub window: Option<u64>,
    pub images: bool,
    /// The one gate this run's tools are listed and called through.
    pub filter: Arc<ToolFilter>,
    /// The paths the `read` tool may open outside the cwd.
    pub read_scope: Arc<ReadScope>,
    /// The session directory and default row count of `history_search`; `None` leaves it out.
    pub history: Option<HistoryScope>,
    /// The hosts the tools that own one reach it through; see `Handles`.
    pub handles: Handles,
    pub services: H,
}

/// What a definition is built from. The contract reads the run's own fields here: its cwd, limits,
/// scratch directory, depth, the names `tools.lazy` lists, the lane flags, the text table, the
/// sandbox and the directories the tools read from. The settings the builder resolved the run from
/// are `config` (`C`), and the session and service handles are `host.services` (`H`).
pub struct ToolEnv<'a, C, H> {
    pub cwd: &'a Path,
    pub limits: ToolLimits,
    pub scratch_dir: &'a Path,
    pub depth: u16,
    /// `tools.lazy`: the names whose schema is not sent each request, mounted as `fr://` devices.
    /// `read` and `write` are never mounted, because they carry the transport.
    pub lazy: &'a [String],
    pub async_threshold_secs: f64,
    /// True when the run's tool names include `jobs`.
    pub jobs_active: bool,
    /// True when the run's tool names include `task`.
    pub offers_task: bool,
    /// True when the run's tool names include the hub tool.
    pub offers_hub: bool,
    /// True when this run is a lane whose tool names do not include `yield`, so its background
    /// jobs stop when its run ends.
    pub lane_without_yield: bool,
    /// True when this lane's parent owns its gate (`Frank unit`/`frank` seats): its `READY` yield is a
    /// handoff, accepted without a gate row, and the parent's claim is the final one. False for
    /// a parentless lane and a child of any other seat, which gate their own claim.
    pub gate_handoff: bool,
    /// True when the run may commit: a lane's write grant (its shell policy's `write`), and every run that is
    /// not a lane, which has no shell refusal. A run that cannot commit yields its `READY <sha>` as a report.
    pub can_write: bool,
    /// `task.landScript` from the loaded settings: the lander the yield's gate ledger names. Empty when unset.
    pub lander: &'a str,
    /// `task.carGated` from the loaded settings: the yield's gate ledger accepts a head with no
    /// green record because the land car that carries it gates the merged head once.
    pub car_gated: bool,
    /// The run-start record the chat's first build persisted: the land line's tip (the line may be
    /// empty), then optional git common dir and branch ref lines. The `yield` claim check reads it through
    /// `ProcessGitView::new` for the already-landed refusal and a removed worktree.
    pub landed_base: Option<String>,
    /// The trunk ref the claim check reads the land line from (`land::trunk_ref`).
    pub trunk: String,
    /// The commit the lane's worktree started at (`LaneRow::start_head`). `None` for a shared checkout
    /// or a run that is not a lane. A ROUTINE yield whose HEAD is still this commit made no commit of its own.
    pub start_head: Option<String>,
    /// The repos a report sha the run's repo does not know is resolved against, from
    /// `task.claimRepos`.
    pub claim_repos: Vec<PathBuf>,
    /// The agent directory. The `memory` tool's default store is `memory/` under it.
    pub agent_dir: &'a Path,
    /// Directory `local://` reads under. Empty config is `local/<root session id>/` under scratch.
    pub local_root: &'a Path,
    /// The agent's skills directory, the root its skills are read from.
    pub skills_dir: &'a Path,
    /// The strings Frank prints, so a tool that prints one reads it from here.
    pub text: &'a TextTable,
    /// The run's sandbox: the profile a shell runs under and the path-escape refusal.
    pub sandbox: &'a Sandbox,
    /// The settings the builder resolved this run from, which the tools' `build` functions read.
    pub config: &'a C,
    /// The run's session and service handles.
    pub host: &'a ToolHost<H>,
}
