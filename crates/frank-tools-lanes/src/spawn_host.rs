//! The run-setup seam a spawned lane reads. The lanes crate may not depend on the runtime crate
//! that holds the setup, so the runtime implements this trait and the task tools hold it as a
//! `dyn SpawnHost`. Each method answers one need the old code reached through `Setup`,
//! `Generation`, `Shared` or `runtime::*`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_ai::catalog::ModelRow;
use frank_config::app::AppDoc;
use frank_loader::models::Resolved;
use frank_loader::playbook::PlaybookFile;
use frank_loader::skills::Skill;
use frank_loader::{Seat, Seats};
use frank_settings::Settings;
use frank_settings::task::TaskSettings;
use frank_tool_api::api::ReadScope;
use frank_tool_api::dispatch::{Catalog, ToolFilter};
use frank_tool_trait::types::BoxFuture;
use frank_types::ToolName;

/// One project's own playbooks, read for a run that starts in its folder: `folder` is its
/// `.frank/playbooks` folder, `trusted` whether the project is trusted by the rules a run there with
/// no flag meets, and `playbooks` what that folder holds (empty when it is not trusted).
pub struct ProjectPlaybooks {
    pub folder: PathBuf,
    pub trusted: bool,
    pub playbooks: Vec<PlaybookFile>,
}

/// Reads one project's playbooks, as `ProjectPlaybooks` describes. A plain function pointer, so a
/// copy of the host the blocking pool runs can hold it.
pub type ProjectLookup = fn(&Path) -> Result<ProjectPlaybooks>;

pub trait SpawnHost {
    /// The effective settings of this run. Old `Generation::settings` (generation.rs:306), read as
    /// `setup.loaded.settings` at task.rs:216, spawn.rs:359-366 and the `generation.settings()` calls in
    /// spawn.rs and revive.rs.
    fn settings(&self) -> &Settings;

    /// The app config document. Old `setup.app` (spawn.rs:363-366: `setup.app.tools`, `setup.app.compaction`).
    fn app(&self) -> &AppDoc;

    /// The working directory. Old `setup.cwd` (adopt.rs:237, revive.rs:83, spawn.rs:454, spawn.rs:1136).
    fn cwd(&self) -> &Path;

    /// Whether this host's project is trusted (`Setup::trusted`). A trusted target project's own
    /// `research.online` setting renders its briefs; an untrusted one keeps the sender's.
    fn project_trusted(&self) -> bool;

    /// The agent directory. Old `setup.agent_dir` (result.rs:20, spawn.rs:177, spawn.rs:883).
    fn agent_dir(&self) -> &Path;

    /// The skills the run loaded. Old `generation.skills` (workflow.rs:33, lane_cmd.rs:2276, result.rs:20).
    fn skills(&self) -> &[Skill];

    /// The seed directory `setup.seed()` returns (spawn.rs:178, spawn.rs:874, spawn.rs:884).
    fn seed(&self) -> &Path;

    /// The profile named on the command line, if any. Old `setup.profile_override` (revive.rs:98, spawn.rs:936).
    fn profile_override(&self) -> Option<&str>;

    /// The playbooks this run reads. Old `generation.playbooks` (result.rs:23, spawn.rs:194, spawn.rs:872).
    fn playbooks(&self) -> &[PlaybookFile];

    /// The lookup that reads a project's own playbooks for a run in its folder, which a task item's
    /// or `frank lane spawn`'s `cwd` and `repo` name (`run_playbooks`).
    fn project_lookup(&self) -> ProjectLookup;

    /// Finds the catalog row for a model id, with the error `Catalog::find` gives. Old `Catalog::find`
    /// on `generation.catalog` (params.rs:230, params.rs:436, spawn.rs:554, spawn.rs:772, spawn.rs:850).
    fn find_model(&self, id: &str) -> Result<ModelRow>;

    /// The seats and the task settings a task check reads. Old `generation.task_check_inputs()`
    /// (generation.rs:289), called at spawn.rs:163, 429, 528, 769, 1045 and revive.rs:151.
    fn task_check_inputs(self: Arc<Self>) -> BoxFuture<'static, (Arc<Seats>, TaskSettings)>;

    /// The seats this run can name. Old `generation.seats` (vibe.rs:142).
    fn seats(&self) -> &Seats;

    /// The tool names a `defaultTools`-style list resolves to. Old `runtime::setup::resolve_tool_names`
    /// (setup.rs:1557), called at task.rs:216, task.rs:231, spawn.rs:165, spawn.rs:817, revive.rs:52.
    fn resolve_tool_names(&self, names: &[String]) -> Result<Vec<ToolName>>;

    /// The tool table of this run: every tool the run builds, which the seats' `tools` lists resolve
    /// against. Old `runtime::tool_table::catalog()` (tool_table.rs:253).
    fn catalog(&self) -> Catalog;

    /// The tool filter with no command-line overrides. Old `runtime::setup::tool_filter` (setup.rs:46),
    /// called at task.rs:218 and task.rs:233 with `&Default::default()`.
    fn tool_filter(&self) -> Result<Arc<ToolFilter>>;

    /// The tool gate and read scope with no command-line overrides. Old `runtime::setup::tool_gate`
    /// (setup.rs:75), called at spawn.rs:809 with `&Default::default()`.
    fn tool_gate(&self) -> Result<(Arc<ToolFilter>, Arc<ReadScope>)>;

    /// The context window of a model row, `None` when it declares none. Old `runtime::setup::row_window`
    /// (setup.rs:88), called at spawn.rs:362.
    fn row_window(&self, row: &ModelRow) -> Option<u64> {
        row.model.context_window.map(u64::from).filter(|window| *window > 0)
    }

    /// The models one launch of `seat` resolves, with no explicit launch model. Old
    /// `runtime::child::launch_models` (child.rs:627), called at spawn.rs:544 with `None`.
    fn launch_models(&self, seat: &Seat) -> Resolved;

    /// Prints each warning, one per line. Old `runtime::setup::print_warnings` (setup.rs:1116), called at
    /// adopt.rs:192, agents.rs:103 and subagents.rs:276.
    fn print_warnings(&self, warnings: &[String]);

    /// The landing hook the task tool runs when a child settles (old tools/task/land.rs, dropped
    /// from this crate; the landing belongs to `frank-build`). `finished` is the child's result
    /// text, `lane` the daemon lane it ran on (its branch is `frank/lane/<lane>`), `parent` the lane
    /// that spawned it (`None` from the root chat), `write` its write grant, without which a
    /// `READY <sha>` is no landing claim, and `final_claim` whether that claim is `Final` (its parent
    /// does not own its gate). A caller that cannot tell the claim mode passes `false` and the
    /// notice is skipped.
    fn land_lane<'a>(
        &'a self,
        finished: &'a mut String,
        goal: &'a str,
        timeout: Duration,
        lane: &'a str,
        parent: Option<&'a str>,
        write: bool,
        final_claim: bool,
    ) -> BoxFuture<'a, ()>;

    /// The setup a child working in `cwd` runs under: `profile` when the item names one, else this
    /// run's own pin; this same run when neither the folder nor the profile differs.
    fn for_child(self: Arc<Self>, cwd: PathBuf, profile: Option<String>) -> BoxFuture<'static, Result<Arc<dyn SpawnHost>>>;

    /// the decision judge the run opens from the global [judge] table (old runtime/hooks.rs LazyDecision); the runtime implements it.
    fn open_judge(&self) -> anyhow::Result<Box<dyn frank_judge::Judge>>;
}

/// Where a task tool reads the run setup now. A rebuild replaces the generation, so each use asks
/// for the current one rather than holding the one built with the tool.
pub trait SpawnSource {
    fn current(&self) -> Arc<dyn SpawnHost>;
}
