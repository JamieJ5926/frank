//! The disk work of a lane's start once its workspace stands: the commit it starts at, its git
//! settings file and the `# Lane` section of its brief. It runs on the blocking pool, so the serving
//! loop waits on none of it.

use super::*;

/// What [`LaneRuntime::start_facts`] read and wrote.
pub(super) struct StartFacts {
    /// A write lane's branch and the commit at its tip. `None` when git's files do not give one, so
    /// the row keeps the head it had.
    pub(super) branch_tip: Option<(String, String)>,
    /// The commit a reader's own detached worktree stands at.
    pub(super) read_head: Option<String>,
    /// The lane's git settings file. `None` when it could not be written, so the lane keeps the
    /// inherited git config.
    pub(super) git_config: Option<PathBuf>,
    /// The `# Lane` section of the brief ([`LaneRuntime::lane_section`]), or why it could not be written.
    /// The caller raises that error only after its refusal checks. `None` when the brief takes no section.
    pub(super) section: Option<Result<String, String>>,
}

impl LaneRuntime {
    /// The job that reads and writes the start's facts, for `spawn_blocking`. It holds the workspace and
    /// hands it back: a caller dropped meanwhile then drops the workspace after the job, so the retire
    /// never runs while the job still writes into the lane dir. `section` is the [`Self::lane_section`]
    /// job of a brief that takes one.
    pub(super) fn start_facts<S>(
        &self,
        lane: &str,
        workspace: Option<LaneWorkspace>,
        write: bool,
        section: Option<S>,
    ) -> impl FnOnce() -> (Option<LaneWorkspace>, StartFacts) + Send + 'static + use<S>
    where
        S: FnOnce() -> Result<String, String> + Send + 'static,
    {
        let git_config = self.lane_gitconfig(lane, workspace.as_ref());
        let row_branch = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.branch.clone());
        let lane = lane.to_owned();
        move || {
            let worktree = workspace
                .as_ref()
                .filter(|workspace| workspace.has_worktree())
                .map(LaneWorkspace::cwd);
            let branch_tip = worktree.filter(|_| write).and_then(|dir| {
                let tip = git_peer::branch_tip(dir, &lane, row_branch.as_deref()).ok()?;
                Some((
                    git_peer::workspace_branch(row_branch.as_deref(), &lane),
                    tip,
                ))
            });
            // A reader's detached worktree has no `start_sha`; its HEAD is the commit allocation used.
            let read_head = worktree
                .filter(|_| !write)
                .and_then(|dir| git_peer::read_head(dir).ok());
            let facts = StartFacts {
                branch_tip,
                read_head,
                git_config: git_config(),
                section: section.map(|section| section()),
            };
            (workspace, facts)
        }
    }

    /// The job that writes the `# Lane` section of a rendered write lane's brief. It reads settings files,
    /// the lane's placed mark and the section's template, so a start runs it off the loop; what it needs
    /// from the runtime is copied here.
    ///
    /// The section names the template texts of the daemon's own agent directory and seed, from the
    /// generation it loaded. Only a top-level worktree lane's brief names a gate (`lane_tree`), so only that
    /// lane reads its own settings for one. The gate is the lane's own repository's, read as that
    /// repository's run reads its settings: this daemon serves many repositories, so its own cwd's settings
    /// do not decide. An untrusted repository's warning is printed, as the daemon prints its other warnings.
    /// A `task.carGated` lane gets no gate clause: it skips its own gate and gates once in the land car.
    pub(super) fn lane_section(
        &self,
        lane: &str,
        agent: Option<&str>,
        cwd: &Path,
        workspace: Option<&LaneWorkspace>,
        review_seat: &str,
        project: anyhow::Result<Option<(PathBuf, frank_settings::factory::FactorySettings)>>,
    ) -> impl FnOnce() -> Result<String, String> + Send + 'static + use<> {
        let (row_branch, top_level) = self
            .orch
            .borrow()
            .lane(lane)
            .map_or((None, false), |row| (row.branch.clone(), row.depth == 0));
        let branch = workspace
            .filter(|workspace| workspace.has_worktree() && !workspace.is_detached())
            .map(|_| git_peer::workspace_branch(row_branch.as_deref(), lane));
        let gated = (branch.is_some() && top_level).then(|| {
            let lane_dir = workspace.map_or(cwd, |workspace| workspace.cwd()).to_path_buf();
            let last = self.last_settings(&lane_dir);
            (lane_dir, last)
        });
        let lands_by_script = !self.settings.get::<TaskSettings>().land_script.is_empty();
        let msg_dir = self.msg_dir();
        let placed_ids = self.placed_ids(lane, agent);
        let daemon = Arc::clone(&self.generation().setup);
        let (lane, review_seat) = (lane.to_owned(), review_seat.to_owned());
        move || {
            // The check text is owned here, since the `LaneGate` borrows it into the call below.
            let mut gate_command = String::new();
            let mut review_check = None;
            if let Some((lane_dir, last)) = gated {
                let setup = or_last(Setup::read_in(lane_dir.clone(), None), &lane_dir, last.as_deref())
                    .map_err(|error| format!("reading the lane's settings: {error:#}"))?;
                for warning in &setup.loaded.warnings {
                    eprintln!("frank-daemon: {warning}");
                }
                let task_settings = setup.loaded.settings.get::<TaskSettings>();
                // A `task.carGated` repository skips the lane's own `frank-factory gate` and gates
                // once in the land car (docs/gate.md): the brief names no gate, as for an unset
                // `task.gateCommand`, and the report opens READY once the commit is made.
                if task_settings.car_gated {
                    // No gate clause: the land car gates this head.
                } else if !lands_by_script
                    && let Some((_, factory)) = project
                        .map_err(|error| format!("reading the project's settings: {error:#}"))?
                {
                    // A plain project that lands here is checked and reviewed by the daemon's own seat.
                    review_check = Some(factory.check_command);
                } else {
                    gate_command = task_settings.gate_command.clone();
                }
            }
            let gate = match review_check.as_deref() {
                Some(check) => frank_loader::brief::LaneGate::Review {
                    check,
                    reviewer: &review_seat,
                },
                None => frank_loader::brief::LaneGate::Command(&gate_command),
            };
            frank_loader::brief::lane_tree(
                branch.as_deref(),
                top_level,
                &lane,
                gate,
                Self::followed_owner(&msg_dir, &placed_ids).is_some(),
                &daemon.agent_dir,
                daemon.seed(),
            )
            .map_err(|error| error.to_string())
        }
    }
}
