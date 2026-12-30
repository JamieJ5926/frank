//! The brief and the run target `frank lane spawn` sends: the playbook fill, the brief check and the target, run before the request is built.

use std::time::Duration;

use frank_archive::session_archive::lane_facts::DeliverableKind;
use frank_isolation::lane_workspace::fetch_default_branch;
use frank_loader::brief::{BRIEFS, BriefParts, NO_REVIEW_LINE, drop_required_reviewer};
use frank_loader::playbook::PlaybookFile;
use frank_rpc::protocol::LaneTarget;
use frank_runtime::runtime::setup::{Setup, resolve_tool_names};
use frank_session::session::store_caps::resolve_transcript;
use frank_settings::factory::FactorySettings;
use frank_settings::repos::ReposSettings;
use frank_settings::task::{Review, TaskSettings};
use frank_settings::tools::ToolsSettings;
use frank_tools_lanes::tools::task::brief_check::{self, PlacementRule, Scope};
use frank_tools_lanes::tools::task::{RunPlaybooks, run_playbooks, strict_brief, with_playbook};

use crate::lane_cmd::SpawnOpts;

/// The brief `frank lane spawn` sends and checks. `--playbook` fills that playbook's skeleton with `--task`
/// as its goal, the way a task item's `playbook` field does. A named-seat (`--role`) lane whose brief names
/// no playbook gets the `task.seatPlaybooks` row, else `task.defaultPlaybook`, as a task child does;
/// `--verbatim`, `--resume` and no `--role` send it as written. The
/// check a task item meets runs on it, and then the named playbook's text goes on top, as for a task
/// child (`with_playbook`); `--verbatim` and `--resume` get none. The names are looked up as a task item's are
/// (`lane_playbooks`): `--profile`'s playbooks, with the project folder of `--cwd` first and of `--repo`'s
/// checkout on this machine after it, when those projects are trusted. Defects come back as one `brief: ...`
/// line each, joined by newlines.
pub(crate) fn spawn_brief(setup: &Setup, opts: &SpawnOpts) -> Result<String, String> {
    let mut playbooks = None;
    let text = checked_brief(setup, opts, &mut playbooks)?;
    // A resumed transcript already holds its brief, and `--verbatim` sends it as written.
    if opts.verbatim || opts.resume.is_some() {
        return Ok(text);
    }
    let text = if brief_check::playbook_of(&text).is_none() {
        text
    } else {
        let run = match playbooks {
            Some(run) => run,
            None => lane_playbooks(setup, opts)?,
        };
        // The read order stays where no copy of the playbook is readable here: a peer machine (`--machine`), or a
        // `--repo` this machine holds no checkout of (`[repos]`), where the child reads its own copy.
        let machine = opts.machine.as_deref().or_else(|| {
            opts.repo
                .as_deref()
                .filter(|repo| setup.loaded.settings.get::<ReposSettings>().checkout(repo).is_none())
        });
        let globals = frank_loader::template::Globals {
            research_online: target_research_online(setup, opts),
            ..setup.loaded.settings.template_globals()
        };
        with_playbook(text, machine, &run, &globals).map_err(|error| format!("brief: {error}"))?
    };
    no_review_brief(setup, opts, text)
}

/// The brief with the no-review line when the lane's setup runs no review, as `start_child` writes it for a task
/// child: the required reviewer seat leaves the `Required seats` line, then the line goes last. The setup is
/// `--profile`'s when the spawn names one, else this run's.
fn no_review_brief(setup: &Setup, opts: &SpawnOpts, text: String) -> Result<String, String> {
    let own = profile_setup(setup, opts.profile.as_deref())?;
    let lane = own.as_ref().unwrap_or(setup);
    if lane.loaded.settings.get::<TaskSettings>().review != Review::None {
        return Ok(text);
    }
    let mut text = drop_required_reviewer(&text);
    text.push('\n');
    text.push_str(NO_REVIEW_LINE);
    Ok(text)
}

/// The lookup a lane's brief names its playbook in, as a task item's `cwd` and `repo` get it: the playbooks
/// `--profile` gives (`load_playbooks`), with the `.frank/playbooks` folder of `--cwd` and of `--repo`'s
/// checkout on this machine first when the project there is trusted. `--repo` is a remote URL, and the lane runs
/// in this machine's `[repos]` checkout of it. Under `--machine` the lane runs on that peer, which holds its own
/// copies, so no local folder is read for `--cwd` or `--repo`. With no `--cwd` the lane runs here, where these
/// playbooks were resolved.
fn lane_playbooks(setup: &Setup, opts: &SpawnOpts) -> Result<RunPlaybooks, String> {
    let playbooks = load_playbooks(setup, opts.profile.as_deref())?;
    let (cwd, repo) = target_dirs(setup, opts)?;
    Ok(run_playbooks(
        &playbooks,
        [cwd.as_deref(), repo.as_deref()],
        frank_runtime::runtime::project_playbooks::lookup,
    ))
}

/// The local `--cwd` and `--repo` checkout folders `lane_playbooks` looks up, both `None` under
/// `--machine` where the peer holds its own copies.
fn target_dirs(setup: &Setup, opts: &SpawnOpts) -> Result<(Option<std::path::PathBuf>, Option<std::path::PathBuf>), String> {
    if opts.machine.is_some() {
        return Ok((None, None));
    }
    let cwd = opts
        .cwd
        .as_deref()
        .map(std::path::absolute)
        .transpose()
        .map_err(|error| format!("--cwd: {error}"))?;
    let repo = opts
        .repo
        .as_deref()
        .and_then(|repo| setup.loaded.settings.get::<ReposSettings>().checkout(repo))
        .map(std::path::Path::to_path_buf);
    Ok((cwd, repo))
}

/// The target project's `research.online` for the lane's brief: the target folder's own value with
/// `--profile` laid over it when that project is trusted, else the sender's with `--profile`. Under
/// `--machine` or an unreadable target or profile setup the sender's value stands, matching `lane_playbooks`.
fn target_research_online(setup: &Setup, opts: &SpawnOpts) -> bool {
    let profile = opts.profile.as_deref();
    let sender_own = profile_setup(setup, profile).ok().flatten();
    let sender_base = sender_own.as_ref().unwrap_or(setup);
    let sender = sender_base.loaded.settings.get::<frank_settings::research::ResearchSettings>().online;
    let Ok((cwd, repo)) = target_dirs(setup, opts) else { return sender };
    let Some(dir) = cwd.or(repo) else { return sender };
    match Setup::read_in(dir, None) {
        Ok(target) if target.trusted => match profile_setup(&target, profile) {
            Ok(own) => own
                .as_ref()
                .unwrap_or(&target)
                .loaded
                .settings
                .get::<frank_settings::research::ResearchSettings>()
                .online,
            Err(_) => sender,
        },
        _ => sender,
    }
}

/// The playbooks the lane resolves: those of `profile`, the spawn's `--profile`, laid over a fresh
/// read of the settings as the daemon does; else this run's.
fn load_playbooks(setup: &Setup, profile: Option<&str>) -> Result<Vec<PlaybookFile>, String> {
    let own = profile_setup(setup, profile)?;
    let setup = own.as_ref().unwrap_or(setup);
    let mut warnings = Vec::new();
    let playbooks = setup
        .playbooks_collecting(&mut warnings)
        .map_err(|error| format!("{error:#}"))?;
    for warning in warnings {
        eprintln!("{warning}");
    }
    Ok(playbooks)
}

/// The setup `profile` names, the spawn's `--profile`, laid over a fresh read of the settings as the daemon does;
/// `None` when no profile is named, and the run's own setup then applies.
fn profile_setup(setup: &Setup, profile: Option<&str>) -> Result<Option<Setup>, String> {
    profile
        .map(|name| {
            Setup::read_in(setup.cwd.clone(), Some(setup.trusted))
                .and_then(|mut own| own.override_profile(Some(name.to_owned())).map(|()| own))
        })
        .transpose()
        .map_err(|error| format!("{error:#}"))
}

/// The brief before the playbook's lead, checked. `loaded` keeps the playbooks `--playbook` read.
fn checked_brief(
    setup: &Setup,
    opts: &SpawnOpts,
    loaded: &mut Option<RunPlaybooks>,
) -> Result<String, String> {
    // A seat that cannot edit changes nothing even under --write, and its yield is a verdict, not code. So
    // it is no writer here. Its tools decide, as for a task item, not `lanes.readOnlySeats`: a seat listed
    // there that has `edit` can still edit and commit.
    let writer = opts.write && role_scope(setup, opts)? == Scope::Writer;
    if writer && opts.playbook.is_some() {
        return Err("brief: --write with --playbook: a writer brief needs its # Target, # Change and # Acceptance, so give the whole brief as --task".to_owned());
    }
    let task_settings = setup.loaded.settings.get::<TaskSettings>();
    let mut text = match &opts.playbook {
        None => opts.task.clone(),
        Some(playbook) => {
            let run = loaded.insert(lane_playbooks(setup, opts)?);
            let globals = frank_loader::template::Globals {
                research_online: target_research_online(setup, opts),
                ..setup.loaded.settings.template_globals()
            };
            let parts = BriefParts {
                name: "",
                goal: &opts.task,
                target: "",
                change: "",
                acceptance: "",
            };
            brief_check::playbook_brief(
                playbook,
                &parts,
                None,
                &run.playbooks,
                Some(&setup.agent_dir.join(BRIEFS)),
                setup.seed(),
                &globals,
            )
            .map_err(|error| format!("{error}{}", run.unknown_hint(playbook)))?
        }
    };
    // A resumed transcript already holds its brief.
    if !opts.verbatim
        && opts.resume.is_none()
        && let Some(role) = opts.role.as_deref()
        && brief_check::playbook_of(&text).is_none()
    {
        let default = frank_tools_lanes::tools::task::default_playbook(role, &task_settings);
        if !default.is_empty() {
            text = format!("playbook: {default}\n{text}");
        }
    }
    // A writer is a code lane: the yield check reads this line, as the task path's brief carries it.
    if writer {
        text.push_str(&DeliverableKind::Code.brief_line());
    }
    // `task.briefCheck` off: the contract check is skipped, so a legacy queue brief spawns as written.
    if !task_settings.brief_check {
        return Ok(text);
    }
    let playbook = brief_check::playbook_of(&text);
    let placement = PlacementRule {
        playbook: playbook.as_deref(),
        playbooks: &task_settings.placement_playbooks,
        values: &task_settings.placement_values,
    };
    let scope = if writer { Scope::Writer } else { Scope::ReadOnly };
    let seat = opts.role.as_deref().unwrap_or(frank_tools_lanes::tools::task::NAME.as_str());
    let strict = strict_brief(seat, &task_settings, setup.loaded.settings.get::<FactorySettings>().enabled);
    // A writer's Target paths are checked against the tracked files of the local checkout it runs in.
    // A --repo or --machine write has no local checkout here, so it checks against none. Only a strict brief checks them.
    let tracked = if writer && strict {
        match spawn_target(opts)? {
            LaneTarget::Local { cwd, .. } => {
                // Fetch the default branch, so a Target landed since the last fetch is tracked.
                // This fetch leaves FETCH_HEAD, which the daemon's `landed_base` reads, so the spawn fetches once.
                let timeout = Duration::from_secs(u64::from(task_settings.claim_push_timeout_secs));
                if let Some(note) = fetch_default_branch(&cwd, timeout) {
                    eprintln!("frank: {note}");
                }
                brief_check::tracked_at(&cwd)
            }
            _ => None,
        }
    } else {
        None
    };
    let problems = brief_check::check_brief(&text, scope, strict, tracked.as_ref(), &placement, &task_settings.metric_list);
    if problems.is_empty() {
        return Ok(text);
    }
    Err(brief_check::refusal_lines("brief", problems).join("\n"))
}

/// The scope of the seat `--role` names (`task` when absent, as the spawn request sends), by the task
/// tool's rule over the seats and default tools this CLI loads.
fn role_scope(setup: &Setup, opts: &SpawnOpts) -> Result<Scope, String> {
    let plugin_dirs = frank_runtime::generation::plugin_agent_dirs(setup)
        .map_err(|error| format!("{error:#}"))?;
    let seats = frank_loader::Seats::load_with(&setup.role_roots(), &plugin_dirs);
    let defaults = resolve_tool_names(&setup.loaded.settings.default_tools)
        .map_err(|error| format!("{error:#}"))?;
    let name = opts.role.as_deref().unwrap_or(frank_tools_lanes::tools::task::NAME.as_str());
    Ok(brief_check::seat_scope(
        frank_runtime::tool_table::catalog(),
        seats.seats.iter().find(|seat| seat.name == name),
        &defaults,
        &setup.loaded.settings.get::<ToolsSettings>().reader_roles,
        None,
    ))
}

/// Where `frank lane spawn` asks the lane to run: the commit `--repo` and `--base` name, or a
/// directory on this machine.
pub(crate) fn spawn_target(opts: &SpawnOpts) -> Result<LaneTarget, String> {
    if let (Some(repo), Some(base)) = (&opts.repo, &opts.base) {
        let repo = frank_settings::repos::identity(repo)
            .ok_or_else(|| format!("--repo {repo}: not a remote URL"))?;
        return Ok(LaneTarget::Repo {
            repo,
            base: base.clone(),
            resume: None,
        });
    }
    // The daemon resolves a relative cwd against its own directory, so the CLI sends the absolute
    // path the spawning shell names.
    let cwd = match &opts.cwd {
        Some(cwd) => {
            std::path::absolute(cwd).map_err(|error| format!("--cwd {}: {error}", cwd.display()))?
        }
        None => {
            std::path::absolute(std::env::current_dir().map_err(|error| format!("cwd: {error}"))?)
                .map_err(|error| format!("cwd: {error}"))?
        }
    };
    if let Some(machine) = &opts.machine {
        return Ok(LaneTarget::Machine {
            machine: machine.clone(),
            cwd,
            transcripts: None,
        });
    }
    // The sweep compresses an idle transcript in place, so a plain `--resume` path can name only its
    // `.jsonl.zst`. The daemon takes the plain form back and the lane's open restores the file.
    let resume = match &opts.resume {
        Some(file) if resolve_transcript(file).is_some_and(|found| found.is_file()) => Some(
            std::path::absolute(file)
                .map_err(|error| format!("--resume {}: {error}", file.display()))?,
        ),
        Some(file) => return Err(format!("--resume {}: not a file", file.display())),
        None => None,
    };
    Ok(LaneTarget::Local {
        cwd,
        transcripts: None,
        resume,
    })
}
