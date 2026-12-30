use super::*;

impl LaneRuntime {
    /// The brief a fresh lane starts with when its task is verbatim: the text as sent, then the worker
    /// rules a rendered brief starts with (a rendered brief has rules first and the goal last).
    pub(super) async fn verbatim_brief(
        &self,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
        task: String,
    ) -> Result<String, SpawnFailure> {
        let failure = |error: String| SpawnFailure {
            code: None,
            message: error,
            refused: false,
        };
        let (_, shared) = self
            .host_shared_off_thread(cwd, profile, trust)
            .await
            .map_err(|error| failure(error.to_string()))?;
        let generation = shared.generation();
        // The rules are read from their file on the blocking pool, off the serving loop.
        tokio::task::spawn_blocking(move || -> Result<String, String> {
            let settings = generation.settings();
            let seed = frank_settings::assets::seed_dir(settings).map_err(|error| error.to_string())?;
            frank_loader::brief::with_worker_rules(
                task,
                &generation.setup.agent_dir,
                &seed,
                settings.get::<frank_settings::factory::FactorySettings>().enabled,
            )
            .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| failure(format!("adding the worker rules to the brief did not finish: {error}")))?
        .map_err(failure)
    }

    /// The brief a fresh lane starts with: its seat's launch template filled with the goal and the
    /// role folder's orders. The seat folder and the `[prompt]` globals come from one Setup, loaded
    /// now for the project the lane is spawned for under the spawn's profile, the way the lane's own
    /// chat loads its settings. A goal renders here, once, when the lane is admitted.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn render_brief(
        &self,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
        seat: &str,
        goal: &str,
        delegable: Option<&str>,
        width: Option<&str>,
        reviewers: Option<&str>,
        priority: Option<&str>,
    ) -> Result<String, SpawnFailure> {
        let failure = |error: String| SpawnFailure {
            code: None,
            message: error,
            refused: false,
        };
        let (_, shared) = self
            .host_shared_off_thread(cwd, profile, trust)
            .await
            .map_err(|error| failure(error.to_string()))?;
        let generation = shared.generation();
        let found = generation
            .seats
            .seats
            .iter()
            .find(|candidate| candidate.name == seat);
        let folder = found.and_then(|candidate| candidate.dir.clone());
        let settings = generation.settings();
        // A width line means the spawn already checked the seat's `spawns` (`width_launch`). Without one, the seat's own tool list at the lane's depth (0 for a lane started here) decides: no `task` tool, or `spawns: []`, means no workers.
        let may_spawn = match found {
            Some(found) => {
                width.is_some() || {
                    let defaults =
                        frank_runtime::runtime::setup::resolve_tool_names(&settings.default_tools)
                            .map_err(|error| failure(error.to_string()))?;
                    let task_settings = settings.get::<TaskSettings>();
                    frank_tools_lanes::tools::task::child_tool_names(
                        frank_runtime::tool_table::catalog(),
                        found,
                        &defaults,
                        &settings.get::<ToolsSettings>().reader_roles,
                        0,
                        task_settings.max_recursion_depth,
                    )
                    .contains(&frank_tools_lanes::tools::task::NAME)
                }
            }
            None => false,
        };
        let lean = frank_settings::priority::lean(settings, priority);
        let (seat, goal) = (seat.to_owned(), goal.to_owned());
        let [delegable, width, reviewers] =
            [delegable, width, reviewers].map(|text| text.map(str::to_owned));
        // The template, the orders and the rules are read from their files on the blocking pool, off the
        // serving loop.
        tokio::task::spawn_blocking(move || -> Result<String, String> {
            let settings = generation.settings();
            let seed = frank_settings::assets::seed_dir(settings).map_err(|error| error.to_string())?;
            frank_loader::brief::lane_brief(
                folder.as_deref(),
                &seat,
                &generation.setup.agent_dir,
                &settings.roles_dir,
                &seed,
                &frank_loader::brief::BriefFill {
                    goal: &goal,
                    delegable: delegable.as_deref(),
                    may_spawn,
                    width: width.as_deref(),
                    reviewers: reviewers.as_deref(),
                },
                &frank_loader::template::Globals {
                    lean,
                    ..settings.template_globals()
                },
            )
            .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| failure(format!("rendering the brief did not finish: {error}")))?
        .map_err(failure)
    }
}
