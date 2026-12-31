//! The phases `build_agent` runs in order, each returning the struct the next phase reads.

use sha2::{Digest, Sha256};

use frank_ai::catalog::supported_levels;

use super::*;

mod mcp_filter;
use mcp_filter::drop_excluded_mcp;
mod session_migrate;
use session_migrate::{maybe_migrate_legacy, migration_pending, named_rename};

/// The inputs `build_agent` was called with, read by every phase.
pub(super) struct Call<'a> {
    pub(super) cwd: Option<&'a Path>,
    pub(super) model_id: Option<&'a str>,
    pub(super) account: Option<&'a str>,
    pub(super) trust_override: Option<bool>,
    pub(super) flags: &'a SessionFlags<'a>,
    pub(super) ask: Option<AskSender>,
    pub(super) approvals: Option<ApprovalSender>,
    pub(super) task_look: TaskLook,
    pub(super) reason: SessionStartReason,
    pub(super) lanes: LaneSlot,
    pub(super) lane: Option<LaneSpec<'a>>,
    pub(super) jobs: Option<&'a Arc<frank_tools::jobs::Jobs>>,
    pub(super) children: Option<Arc<frank_lanes::children::ChildRegistry>>,
    pub(super) replaces_lane: bool,
    /// Whether the opened session is installed as its file's writer before anything is written.
    pub(super) install: bool,
}

/// The owning chat's approval journal this chat's held calls and its children's write to. A helper
/// lane inherits its owning chat's journal; a chat with an asker owns the journal under its folder,
/// stamped with its own session. A chat with neither owns none, so its held calls ask nobody.
pub(super) fn approval_target(
    inherited: Option<&frank_lanes::children::ApprovalTarget>,
    approvals: Option<&ApprovalSender>,
    setup: &Setup,
    session: &str,
) -> Option<frank_lanes::children::ApprovalTarget> {
    inherited.cloned().or_else(|| {
        let settings = &setup.loaded.settings;
        approvals.map(|_| frank_lanes::children::ApprovalTarget {
            dir: setup.cwd.join(&settings.get::<frank_settings::safety::ApprovalsSettings>().dir),
            session: session.to_owned(),
        })
    })
}

/// Phases 1 and 2: the setup the run loads or keeps, the session it opens, and the seat a lane runs.
pub(super) struct Launch {
    /// The owner of the copy a `--fork` made; `build_agent` takes it for the chat.
    pub(super) fork_copy: Option<frank_session::session::ForkCopyGuard>,
    setup: Arc<Setup>,
    shared: Arc<Shared>,
    built_stamp: InputStamp,
    generation: Arc<Generation>,
    dirs: SessionDirs,
    session: SessionManager,
    opening_notes: Vec<String>,
    lane_seat: Option<frank_loader::Seat>,
    lane_run: Option<LaneRun>,
}

/// Phases 3 to 5: model, route, thinking level, tool gate.
pub(super) struct RouteChoice {
    setup: Arc<Setup>,
    shared: Arc<Shared>,
    built_stamp: InputStamp,
    generation: Arc<Generation>,
    lane_seat: Option<frank_loader::Seat>,
    lane_run: Option<LaneRun>,
    session: Rc<RefCell<SessionManager>>,
    root: String,
    route: Rc<RefCell<Route>>,
    row: ModelRow,
    chain: Option<String>,
    thinking: ThinkingLevel,
    asked: ThinkingLevel,
    filter: Arc<frank_tool_api::dispatch::ToolFilter>,
    read_scope: Arc<frank_tool_api::api::ReadScope>,
    dir: PathBuf,
    sessions_root: PathBuf,
    cooldown: CooldownPolicy,
    rotation: usize,
    launched: Option<String>,
    warnings: Vec<String>,
}

/// Phases 6 to 8: subagents, tool host, MCP servers, tools and extension offers.
pub(super) struct ToolSurface {
    setup: Arc<Setup>,
    shared: Arc<Shared>,
    generation: Arc<Generation>,
    built_stamp: InputStamp,
    lane_seat: Option<frank_loader::Seat>,
    lane_run: Option<LaneRun>,
    session: Rc<RefCell<SessionManager>>,
    root: String,
    route: Rc<RefCell<Route>>,
    row: ModelRow,
    chain: Option<String>,
    thinking: ThinkingLevel,
    asked: ThinkingLevel,
    dir: PathBuf,
    sessions_root: PathBuf,
    cooldown: CooldownPolicy,
    rotation: usize,
    chosen_model: Rc<RefCell<Option<String>>>,
    warnings: Vec<String>,
    offline: bool,
    mcp_servers: frank_mcp::mcp::McpServers,
    registry: Rc<Registry>,
    pump: UnboundedReceiver<Pump>,
    callers: Rc<Callers>,
    filter: Arc<frank_tool_api::dispatch::ToolFilter>,
    direct: Vec<Box<dyn AgentTool>>,
    lane_extensions: Option<chat_hooks::SeatExtensions>,
    branch: frank_tool_api::api::BranchMark,
    todo: frank_session::session::todo::TodoList,
    todo_offered: bool,
    conflicts: Arc<frank_tools::conflict::Conflicts>,
    answers: Arc<frank_tools_lanes::answers::AnswerInbox>,
    board: frank_lanes::board::Mount,
    write_limit: frank_sandbox::WriteLimit,
    released: frank_sandbox::Released,
    grants: frank_agent::safety_gate::Grants,
    browser_page: chat_hooks::BrowserPage,
    children: Arc<frank_lanes::children::ChildRegistry>,
    jobs: Arc<frank_tools::jobs::Jobs>,
    last_assistant: frank_tools_lanes::tools::yield_tool::LastAssistantText,
    definitions: Vec<frank_tool_api::api::ToolDefinition>,
    prompt: prompt::PromptSections,
    // The stored prompt a resume reuses, or `None` for a fresh build, which is stored once installed.
    base: Option<SystemPromptEntry>,
    fresh: bool,
    devices: Rc<frank_tools::device::Devices>,
    stream: Vec<frank_agent::agent::StreamRule>,
}

/// Phase 9: the hooks and the gate the run's agent is wired with, and its finished direct tools.
pub(super) struct Wiring {
    tools: ToolSurface,
    chain_name: Rc<RefCell<Option<String>>>,
    hooks: Hooks,
    plan: chat_hooks::ToolUseState,
    direct: Vec<Box<dyn AgentTool>>,
    notices: Rc<RefCell<Vec<String>>>,
    role_warnings: command_hooks::Warnings,
    todo_start: crate::todo_start::Mounted,
    reminder: crate::todo_reminder::Mounted,
}

/// Phases 1 and 2 of `build_agent`.
pub(super) async fn launch(call: &Call<'_>, reuse: &Option<Reuse<'_>>) -> Result<Launch> {
    let cwd = call.cwd;
    let trust_override = call.trust_override;
    let flags = call.flags;
    let lane = &call.lane;
    // A rebuild that may keep the generation the caller already holds skips reading the settings,
    // the theme and the prompt assets a second time. The profile the opened session records then
    // decides whether the load can really be kept: a session under the same profile reuses it, and
    // any other outcome falls back to the load below.
    let mut loaded = match reuse.as_ref() {
        Some(reuse) => LoadedSetup::Kept(Arc::clone(&reuse.setup)),
        None => LoadedSetup::Fresh(Box::new(load_setup(cwd, trust_override)?)),
    };
    if let LoadedSetup::Fresh(setup) = &mut loaded {
        let profile = flags.overrides.pinned_profile(&setup.loaded.settings.print_profile);
        setup.override_profile(profile)?;
        setup.override_run(flags.overrides);
        setup.run_off.print = flags.overrides.print && !flags.lease_session;
    }
    let probe: &Setup = match &loaded {
        LoadedSetup::Fresh(setup) => setup.as_ref(),
        LoadedSetup::Kept(setup) => setup.as_ref(),
    };
    let dirs = session_dir(flags.session_dir, &probe.app.session_dir_env, env::var(&probe.app.session_dir_env).ok().as_deref(), probe.loaded.settings.session_dir.as_deref(), &probe.cwd, &probe.agent_dir.join(&probe.app.sessions_dir_name))?;
    let mut opening_notes = Vec::new();
    // A profile the user picked for this run (`--profile`, `FRANK_PROFILE`, a daemon open request), not
    // the print profile a new print session pins. Only a pick is recorded as chosen.
    let picked = flags.overrides.profile.is_some();
    // A named file the sweep renames must be repointed before it opens, or the open mints an empty
    // session at the old path. Id targets re-scan after the sweep and need no adjustment.
    let pending = migration_pending(&dirs.dir, flags).then(|| (
        flags.session.and_then(|target| named_rename(target, &probe.cwd, &dirs.dir, false)),
        flags.fork.and_then(|target| named_rename(target, &probe.cwd, &dirs.dir, false)),
        flags.claimed.and_then(|(path, _)| named_rename(path, &probe.cwd, &dirs.dir, true)),
    ));
    let (note, renamed) = maybe_migrate_legacy(&dirs.dir, flags);
    if let Some(note) = note { opening_notes.push(note); }
    // Repoint only when its own canonical destination is among the renames and the selected file
    // no longer lives at its source: gone, or holding another transcript (a name-swap occupant).
    // A skipped duplicate still lives there, proven by its unchanged header id, and opens there.
    let renamed_to = |pending: &Option<(PathBuf, PathBuf, String)>| pending.as_ref().and_then(|(source, dest, id)| {
        let renamed_here = renamed.iter().any(|path| path.file_name() == dest.file_name());
        let still_selected = renamed_here && std::fs::metadata(source).is_ok_and(|meta| meta.is_file())
            && frank_session::session::store::read_header(source).is_some_and(|header| &header.id == id);
        (renamed_here && !still_selected).then(|| dest.to_str().map(str::to_owned)).flatten()
    });
    let new_session = pending.as_ref().and_then(|(session, _, _)| renamed_to(session));
    let new_fork = pending.as_ref().and_then(|(_, fork, _)| renamed_to(fork));
    let new_claimed = pending.as_ref().and_then(|(_, _, claimed)| renamed_to(claimed));
    let shadow = SessionFlags {
        session: new_session.as_deref().map(Some).unwrap_or(flags.session),
        fork: new_fork.as_deref().map(Some).unwrap_or(flags.fork),
        claimed: match (new_claimed.as_deref(), flags.claimed) { (Some(path), Some((_, id))) => Some((path, id)), _ => flags.claimed },
        ..*flags
    };
    let flags = &shadow;
    if let Some(id) = flags.session_id {
        refuse_descriptor_held_id(probe, id, &probe.cwd, &dirs.dir)?;
    }
    let opened = open_session(flags, call.install, &dirs.dir, &probe.cwd, probe.loaded.settings.get::<SessionSettings>().title_max_chars).await?;
    // The copy's owner is declared first, so a failure below drops the session before it.
    let fork_copy = opened.1;
    let mut session = opened.0;
    // The session decides its profile before anything is built under one: a session that records
    // a profile resumes under it, and a profile that no longer loads runs from its snapshot.
    let kept_current = match &loaded {
        LoadedSetup::Kept(setup) => profile_is_current(setup, &session)?,
        LoadedSetup::Fresh(_) => false,
    };
    let setup: Arc<Setup> = match loaded {
        LoadedSetup::Kept(setup) if kept_current => {
            opening_notes.extend(profile_resume::record_kept(&setup, &mut session, picked).await?);
            setup
        }
        LoadedSetup::Kept(_) => {
            // The load a kept generation falls back to starts from `activeProfile`, so the pin the fresh
            // load above applies must be applied here too: a revived lane keeps the profile it was pinned to.
            let mut setup = load_setup(cwd, trust_override)?;
            let profile = flags.overrides.pinned_profile(&setup.loaded.settings.print_profile);
            setup.override_profile(profile)?;
            setup.override_run(flags.overrides);
            setup.run_off.print = flags.overrides.print && !flags.lease_session;
            if lane.is_none() && profile_resume::applies() {
                opening_notes.extend(profile_resume::settle(&mut setup, &mut session, picked)?);
            }
            Arc::new(setup)
        }
        LoadedSetup::Fresh(mut setup) => {
            if lane.is_none() && profile_resume::applies() {
                opening_notes.extend(profile_resume::settle(setup.as_mut(), &mut session, picked)?);
            }
            Arc::new(*setup)
        }
    };
    let (shared, built_stamp) = match reuse.as_ref() {
        Some(reuse) if Arc::ptr_eq(&reuse.setup, &setup) => (Arc::clone(&reuse.shared), reuse.built_stamp),
        _ => {
            let stamp = crate::generation::stamp_for_build(&setup);
            (Arc::new(Shared::load(setup.clone())?), stamp)
        }
    };
    let generation = shared.generation();
    let lane_seat = named_seat(&generation, lane.as_ref().and_then(|lane| lane.seat))?.cloned();
    let lane_run = lane.as_ref().map(|lane| LaneRun {
        lane_id: lane.board.as_ref().map(|(_, id)| id.clone()),
        seat: lane.seat.map(str::to_owned),
        mcp: lane_seat.as_ref().and_then(|seat| seat.mcp.clone()),
        mcp_exclude: lane_seat.as_ref().map(|seat| seat.mcp_exclude.clone()).unwrap_or_default(),
        extension_tools: lane_seat.as_ref().map(|seat| seat.extension_tools.clone()),
        cache_retention: lane_seat.as_ref().and_then(|seat| seat.cache_retention),
        depth: lane.depth,
        context: lane.context.map(str::to_owned),
        delegation_cap: lane.delegation,
        can_write: lane.shell.as_ref().is_none_or(|shell| shell.write),
        gate_handoff: lane.gate_handoff,
        result_check: lane.result_check,
        approval_target: lane.approval_target.clone(),
        requester: lane.requester.to_owned(),
        start_head: lane.start_head.clone(),
        lane_folder: lane.lane_folder.clone(),
    });
    Ok(Launch {
        fork_copy,
        setup,
        shared,
        built_stamp,
        generation,
        dirs,
        session,
        opening_notes,
        lane_seat,
        lane_run,
    })
}

/// Phases 3 to 5 of `build_agent`.
pub(super) fn route_choice(launch: Launch, call: &Call<'_>) -> Result<RouteChoice> {
    let Launch {
        fork_copy: _,
        setup,
        shared,
        built_stamp,
        generation,
        dirs,
        mut session,
        opening_notes,
        lane_seat,
        lane_run,
    } = launch;
    let model_id = call.model_id;
    let account = call.account;
    let flags = call.flags;
    let lane = &call.lane;
    let seat = lane_seat.as_ref();
    // A lane resolves its model by the launch precedence rule: the model the spawn names, the seat's
    // playbook, the profile's rows, then the seat's own models. It takes the one `first_usable` picks,
    // else the default model, and never the chain. A lane that carries a chain and names no model takes
    // the first row of that chain instead, not this machine's rows for the seat.
    let mut warnings = Vec::new();
    let lane_launch = seat.map(|seat| child::launch_models(seat, model_id, &generation));
    // With no model named, a chain whose every row is on a switched-off provider counts as empty, so the
    // lane takes this machine's rows. Nothing is stored: `frank provider on` brings the chain back.
    let lane_chain = lane
        .as_ref()
        .map(|lane| lane.chain.as_slice())
        .filter(|chain| model_id.is_some() || !generation.all_off(chain))
        .unwrap_or_default();
    let carried = Some(lane_chain).filter(|chain| model_id.is_none() && !chain.is_empty());
    let seat_model = lane_launch.as_ref().and_then(|launch| {
        warnings.extend(launch.diagnostics.iter().cloned());
        generation.first_usable(carried.unwrap_or(&launch.models)).map(|(id, _)| id)
    });
    let launched = model_id.map(str::to_owned);
    let model_id = seat_model.or(model_id);
    // The rows a lane falls back through: the rows its precedence rule resolved. A spawn that
    // named a model resolves to that model alone — the seat's own rows are the levels the launch
    // override replaced, so the lane never runs or falls back onto one. A spawn that carries
    // a chain beside its model (a panel-bound reviewer) walks it, on quota or billing failures only.
    let lane_rows: Vec<ModelRow> = match (&lane_launch, seat) {
        (Some(launch), Some(_seat)) => {
            // A placed lane walks its placer's chain, not the machine settings rows.
            let selectors = if lane_chain.is_empty() { &launch.models[..] } else { lane_chain };
            let mut rows: Vec<ModelRow> = Vec::new();
            for selector in selectors {
                let Ok(row) = find_model(generation.settings().default_provider.as_deref(), selector, &generation.catalog) else { continue; };
                if rows.iter().any(|kept| kept.model.key() == row.model.key()) {
                    continue;
                }
                rows.push(row);
            }
            rows
        }
        _ => Vec::new(),
    };
    let Setup {
        app,
        agent_dir,
        loaded,
        global_only,
        kept_providers: _,
        person_disabled_providers: _,
        ..
    } = &*setup;
    // A bad `prewalk.*` setting fails the run before its model or level is recorded.
    if flags.overrides.prewalk && lane.is_none() {
        prewalk::prewalk_model(generation.settings(), agent_dir)?;
    }
    // Print mode never draws a theme, so an unknown name would otherwise fall back without a word.
    if frank_settings::theme_override().is_some() {
        chat_theme::resolve_chat_lenient(loaded.settings.theme_name(), agent_dir)?;
    }
    let SessionDirs {
        dir,
        root: sessions_root,
    } = dirs;
    warnings.extend(opening_notes);
    let metrics = loaded.settings.get::<MetricsSettings>();
    if metrics.enabled && !flags.no_session {
        let path = frank_archive::index::Location::of(agent_dir, &global_only.settings).path()?;
        session.set_call_sink(index_call_sink(
            path,
            metrics.busy_timeout_ms,
            metrics.slow_index_call_ms,
        ));
    }
    chat::install_archive_sink(&mut session, agent_dir, &global_only.settings, flags.no_session);
    // A lane indexes the calls it makes as it makes them, under the lane its parent journals them
    // as, so the index holds a running child beside a running parent.
    if let Some(label) = lane.as_ref().and_then(|lane| lane.lane) { session.set_lane(label); }
    if let Some(trigger) = lane.as_ref().and_then(|lane| lane.trigger) { session.set_trigger(trigger); }
    // Queued-at: the instant the spawner decided this lane should run. It rides the
    // transcript header so the archive sweep can record it on the lane_runs row; a
    // lane spawned with no queue carries None and the archive then records
    // queued_at_ms = started_ms, so its wait reads 0.
    if let Some(queued_at_ms) = lane.as_ref().and_then(|lane| lane.queued_at_ms) { session.set_queued_at_ms(queued_at_ms); }
    let replay = session.context_head()?;
    let pass = session.prewalk_pass()?;
    // A walking pass left the session on the prewalk model and level: the run resumes on the seat.
    let walking = prewalk::walking_seat(&pass);
    let cooldown = global_only
        .settings
        .get::<frank_settings::providers::AccountsSettings>()
        .cooldown_policy();
    let chain = global_only
        .settings
        .chain
        .as_deref()
        .filter(|_| model_id.is_none() && lane.is_none());
    let (route, model_source) = match chain {
        Some(name) => (
            accounts::route_for_chain(
                name,
                &generation.accounts,
                agent_dir,
                account,
                cooldown,
                generation.disabled_providers(),
            )?,
            ModelSource::Restored,
        ),
        None => {
            if model_id.is_none() && flags.overrides.provider.is_some() {
                bail!("--provider requires --model")
            }
            let user = session.user_model_pick()?.map(|model| format!("{}/{}", model.provider, model.model_id));
            // A bare id can match rows under several providers; the qualified form is exact.
            let restored = walking.map(|(seat, _)| seat.to_owned()).or_else(|| {
                replay.model.as_ref().map(|model| format!("{}/{}", model.provider, model.model_id))
            });
            // The profile slot takes the profile's own `root` rows only; a `modelRoles.root` row
            // ranks below the recorded model, in `role_default`, so a resume keeps its model.
            let profile_names_root = !setup.selected_profile().profile.models.get(ROOT_ROLE).is_none_or(|rows| rows.is_empty());
            let profile = if lane.is_some() {
                None
            } else {
                let root = models::resolve(&models::Request {
                    role: ROOT_ROLE,
                    launch: None,
                    launch_thinking: None,
                    playbook: None,
                    profile: Some(&setup.selected_profile().profile),
                    role_models: &[],
                    role_thinking: None,
                    model_roles: &loaded.settings.model_roles,
                });
                warnings.extend(root.diagnostics);
                let (found, skipped) = generation
                    .catalog
                    .first_found(&root.models, generation.disabled_providers());
                warnings.extend(skipped);
                found.map(|row| format!("{}/{}", row.model.provider, row.model.id))
            };
            // A candidate on a switched-off provider is no candidate, so the next one wins. The
            // route refusal fires only when none is left.
            let disabled = generation.disabled_providers();
            let is_on = |selector: &&str| {
                generation
                    .catalog
                    .find(selector)
                    .map_or(true, |row| !disabled.contains(&row.model.provider))
            };
            let chosen = profile_resume::choose_model(profile_resume::ModelCandidates {
                launch: model_id,
                user: user.as_deref().filter(is_on),
                profile: profile.as_deref().filter(|_| profile_names_root),
                restored: restored.as_deref().filter(is_on),
                role_default: profile.as_deref().filter(|_| !profile_names_root),
            });
            let (mut row, source) = match chosen {
                Some((ModelSource::Launch, id)) => (
                    find_model(
                        flags
                            .overrides
                            .provider
                            .as_deref()
                            .or(loaded.settings.default_provider.as_deref()),
                        id,
                        &generation.catalog,
                    )?,
                    ModelSource::Launch,
                ),
                Some((source, selector)) => match generation.catalog.find(selector) {
                    Ok(row) => (row, source),
                    Err(_) => {
                        warnings.push(format!(
                            "Warning: Could not restore model {selector} (model no longer exists)."
                        ));
                        let row = default_model_for_run(
                            &setup,
                            loaded,
                            app,
                            &generation.catalog,
                            &generation.accounts,
                            generation.disabled_providers(),
                        )?;
                        warnings.push(format!(
                            "Falling back to: {}/{}",
                            row.model.provider, row.model.id
                        ));
                        (row, ModelSource::Restored)
                    }
                },
                // This catalog has no row of the carried chain, so the lane fails on the first one by name
                // rather than run this machine's default model.
                None if let Some(id) = carried.and_then(|chain| chain.first()) => (
                    find_model(loaded.settings.default_provider.as_deref(), id, &generation.catalog)?,
                    ModelSource::Launch,
                ),
                None => (
                    default_model_for_run(
                        &setup,
                        loaded,
                        app,
                        &generation.catalog,
                        &generation.accounts,
                        generation.disabled_providers(),
                    )?,
                    ModelSource::Restored,
                ),
            };
            let route = if lane_rows.is_empty() {
                // Only lanes may fall back to the peer's own accounts when the relay goes down.
                if lane.is_none() && row.relay.is_some() {
                    row.fallback = None;
                }
                accounts::route_for_row(
                    &row,
                    &generation.accounts,
                    agent_dir,
                    account,
                    cooldown,
                    generation.disabled_providers(),
                )
                .map_err(|refused| {
                    if lane.is_none() && account.is_none() && flags.overrides.api_key.is_none() {
                        setup.sign_in_or(refused, &row, &generation.accounts)
                    } else {
                        refused
                    }
                })?
            } else {
                accounts::route_for_rows(
                    &lane_rows,
                    &generation.accounts,
                    agent_dir,
                    account,
                    cooldown,
                    generation.disabled_providers(),
                )?
            };
            let route = if launched.is_some() && lane.as_ref().is_some_and(|spec| !spec.chain.is_empty()) {
                // No steps of its own: the route keeps the rows built above.
                route.with_chain(&frank_ai::accounts::ChainConfig {
                    name: String::new(),
                    steps: Vec::new(),
                    fallback_on: frank_ai::accounts::FallbackOn::UsageLimit,
                    revert: Default::default(),
                })
            } else {
                route
            };
            (route, source)
        }
    };
    let rotation = lane
        .as_ref()
        .and_then(|lane| lane.board.as_ref())
        .and_then(|(_, id)| id.strip_prefix("lane-")?.parse().ok())
        .unwrap_or(0);
    let mut route = route.rotated(rotation);
    // A resumed or revived lane goes on with the provider of its last kept reply. A route with no step of that
    // provider is rebuilt on the model the reply came from, unless the spawn named a model (which decides the route)
    // or the provider is switched off (which moves the lane to another provider).
    if lane.is_some()
        && let Some((provider, id)) = Chat::kept_reply(&session)
        && !generation.disabled_providers().contains(&provider)
    {
        route.bind(&provider);
        if launched.is_none() && route.current().0.model.provider != provider {
            let selector = format!("{provider}/{id}");
            warnings.push(format!(
                "Warning: the lane has replies from {provider}, so it resumes on {selector}, not {}",
                route.current().0.model.key()
            ));
            route = accounts::route_for_row(
                &generation.catalog.find(&selector)?,
                &generation.accounts,
                agent_dir,
                account,
                cooldown,
                generation.disabled_providers(),
            )?
            .rotated(rotation);
        }
    }
    // A resumed or revived session stays on the account of its last turn, whose provider holds the
    // prompt cache. A session with none keeps the lane-number spread.
    let last_call = Chat::last_turn_call(&session)?;
    let last_account = last_call.as_ref().and_then(|call| call.account.clone());
    if let Some(label) = &last_account {
        route.start_on_account(label);
    }
    let row = route.current().0.clone();
    if row.relay.is_some()
        && let Some(call) = &last_call
        && call.provider == row.model.provider
        && call.model_requested == row.model.id
        && let Some(label) = &call.account
        && let Some(key) = frank_types::prompt_cache_key(Some(&session.header().id))
    {
        frank_ai::relay::remember_account(
            key.to_string(),
            row.model.key().to_string(),
            label.clone(),
        );
    }
    if let Some(key) = &flags.overrides.api_key {
        frank_ai::credentials::set_runtime_key(&row.model.provider, key.expose());
    }
    let route = Rc::new(RefCell::new(route));
    let recorded = replay.model.as_ref().is_some_and(|model| {
        model.provider == row.model.provider && model.model_id == row.model.id
    });
    if !recorded {
        session.append_model_change(
            &row.model.provider,
            &row.model.id,
            model_source,
            None,
            None,
            Vec::new(),
        )?;
    }
    let recorded_level = replay
        .thinking_level
        .as_deref()
        .filter(|_| replay.has_messages);
    let saved = walking
        .map(|(_, level)| level)
        .filter(|_| replay.has_messages)
        .or(recorded_level);
    let asked = flags
        .overrides
        .thinking(saved, child::launch_level(lane_launch.as_ref(), &loaded.settings));
    let (thinking, notice) = clamp_with_notice(asked, &supported_levels(&row));
    warnings.extend(notice);
    if recorded_level.and_then(ThinkingLevel::from_name) != Some(thinking) {
        session.append_thinking_level_change(thinking)?;
    }
    // After the model change above, which may read as a user pick and so end the pass.
    warnings.extend(prewalk::resume_pass(
        &mut session,
        &pass,
        flags.overrides.prewalk,
        &row,
        asked,
    )?);
    let session = Rc::new(RefCell::new(session));
    let root = session.borrow().header().id.clone();
    let (filter, read_scope) = tool_gate(&setup, flags.overrides)?;
    let chain = chain.map(str::to_owned);
    Ok(RouteChoice {
        shared,
        built_stamp,
        generation,
        lane_seat,
        lane_run,
        session,
        root,
        route,
        row,
        chain,
        thinking,
        asked,
        filter,
        read_scope,
        dir,
        sessions_root,
        cooldown,
        rotation,
        launched,
        warnings,
        setup,
    })
}

/// Where a seat's lane starts on a chain: the chain entry `entry` that names `row`, the row its route
/// starts on. When the route refuses, `refusal` is the error the lane stops with and `row` is the
/// chain's first row, the one that error names when every row of the chain is switched off.
pub struct SeatStart<'a> {
    pub entry: &'a str,
    pub row: ModelRow,
    pub refusal: Option<anyhow::Error>,
}

impl Generation {
    /// The model a lane whose chain is `models` starts on: the first id the catalog has a row for, with
    /// that row. There is no provider check here; lane routing checks providers later. `None` when the
    /// catalog has a row for none, and the lane takes [`Generation::default_row`].
    pub fn first_usable<'a>(&self, models: &'a [String]) -> Option<(&'a str, ModelRow)> {
        let provider = self.settings().default_provider.as_deref();
        models.iter().find_map(|id| {
            let row = find_model(provider, id, &self.catalog).ok()?;
            Some((id.as_str(), row))
        })
    }

    /// Whether every row the catalog has for `models` is on a switched-off provider. False when it has none.
    fn all_off(&self, models: &[String]) -> bool {
        let provider = self.settings().default_provider.as_deref();
        let mut rows = models
            .iter()
            .filter_map(|id| find_model(provider, id, &self.catalog).ok())
            .peekable();
        rows.peek().is_some() && rows.all(|row| accounts::is_off(&row, self.disabled_providers()))
    }

    /// The row a run starts on when nothing names a model for it, or the error it stops with.
    pub fn default_row(&self) -> Result<ModelRow> {
        default_model_for_run(
            &self.setup,
            &self.setup.loaded,
            &self.setup.app,
            &self.catalog,
            &self.accounts,
            self.disabled_providers(),
        )
    }

    /// `Chat::model_levels` for a lane that has no chat yet, read from this generation's catalog.
    pub fn model_levels(&self, selector: &str) -> Result<(String, bool, Vec<ThinkingLevel>)> {
        let row = self.catalog.find(selector)?;
        let levels = supported_levels(&row);
        Ok((
            format!("{}/{}", row.model.provider, row.model.id),
            row.model.reasoning,
            levels,
        ))
    }

    /// Where a seat whose chain is `models` starts a lane, the way `route_choice` routes a seat with no
    /// launch model and no pin: the chain's rows, each resolved and kept once, go to `route_for_rows`
    /// with the run's disabled providers, so a row whose provider is switched off is left out and the
    /// route starts on the next one. `None` when the catalog has no row of the chain, which takes
    /// [`Generation::default_row`].
    pub fn seat_start<'a>(&self, models: &'a [String]) -> Result<Option<SeatStart<'a>>> {
        let provider = self.settings().default_provider.as_deref();
        let mut names: Vec<&'a str> = Vec::new();
        let mut rows: Vec<ModelRow> = Vec::new();
        for id in models {
            let Ok(row) = find_model(provider, id, &self.catalog) else {
                continue;
            };
            if rows.iter().any(|kept| kept.model.key() == row.model.key()) {
                continue;
            }
            names.push(id.as_str());
            rows.push(row);
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let cooldown = self
            .setup
            .global_only
            .settings
            .get::<frank_settings::providers::AccountsSettings>()
            .cooldown_policy();
        let routed = accounts::route_for_rows(
            &rows,
            &self.accounts,
            &self.setup.agent_dir,
            None,
            cooldown,
            self.disabled_providers(),
        );
        Ok(Some(match routed {
            Ok(route) => {
                let start = route.current().0.model.key();
                let index = rows
                    .iter()
                    .position(|row| row.model.key() == start)
                    .context("the route starts on a row the chain does not name")?;
                SeatStart {
                    entry: names[index],
                    row: rows.swap_remove(index),
                    refusal: None,
                }
            }
            Err(refusal) => SeatStart {
                entry: names[0],
                row: rows.swap_remove(0),
                refusal: Some(refusal),
            },
        }))
    }
}

impl Chat {
    /// The `(provider, model)` of the last reply on the session's branch that later requests carry.
    fn kept_reply(session: &SessionManager) -> Option<(String, String)> {
        session
            .branch_messages_newest_first()
            .map_while(Result::ok)
            .find_map(|message| match message {
                frank_types::Message::Assistant(reply)
                    if frank_ai::accounts::is_kept_reply(&reply) =>
                {
                    Some((reply.provider, reply.model))
                }
                _ => None,
            })
    }

    /// The model `session` runs on, when its provider gave the last kept reply. `None` for a lane moved to
    /// another provider that has not answered yet.
    pub fn answering_model(session: &SessionManager) -> Option<String> {
        let (provider, _) = Chat::kept_reply(session)?;
        let change = session.last_model_change()?;
        (change.provider == provider).then(|| format!("{provider}/{}", change.model_id))
    }

    /// The provider of this chat's last kept reply, which an automatic step does not leave.
    pub fn kept_provider(&self) -> Option<String> {
        Chat::kept_reply(&self.session.borrow()).map(|(provider, _)| provider)
    }
}

/// Keeps the servers of `config` that the seat starts: the ones its `mcp` list names, else every
/// plain row and the frank rows its grants reach, less its `mcpExclude`. Returns one line per name
/// of that list the config has no server for.
fn narrow_to_seat(
    config: &mut frank_mcp::mcp::config::LoadedMcpConfig,
    seat: Option<&frank_loader::Seat>,
    mcp_exclude: &[String],
) -> Vec<String> {
    let missing = match seat {
        Some(seat) => match seat.mcp.as_deref() {
            Some(names) => config.select_only(names),
            None => {
                config.keep_reached(&seat.extension_tools);
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    config
        .servers
        .retain(|entry| !mcp_exclude.contains(&entry.name));
    missing
}

/// Phases 6 to 8 of `build_agent`.
pub(super) async fn tool_surface(
    choice: RouteChoice,
    call: &Call<'_>,
    reuse: &mut Option<Reuse<'_>>,
) -> Result<ToolSurface> {
    let RouteChoice {
        setup,
        shared,
        built_stamp,
        generation,
        lane_seat,
        lane_run,
        session,
        root,
        route,
        row,
        chain,
        thinking,
        asked,
        filter,
        read_scope,
        dir,
        sessions_root,
        cooldown,
        rotation,
        launched,
        mut warnings,
    } = choice;
    let seat = lane_seat.as_ref();
    let lane = &call.lane;
    let flags = call.flags;
    let Setup {
        cwd,
        app,
        children: children_config,
        agent_dir,
        loaded,
        kept_providers: _,
        person_disabled_providers: _,
        ..
    } = &*setup;
    let callers: Rc<Callers> = Rc::default();
    let children = call
        .children
        .clone()
        .unwrap_or_else(|| Arc::new(frank_lanes::children::ChildRegistry::new()));
    let chosen_model = Rc::new(RefCell::new(launched));
    let subagents = Subagents::with_callers(
        shared.clone(),
        route.clone(),
        thinking,
        call.task_look.clone(),
        Rc::clone(&callers),
        Arc::clone(&children),
        Rc::clone(&call.lanes),
        lane.is_none(),
    );
    // Seat problems join the other build warnings, so print and chat each show them once.
    for line in &generation.seats.diagnostics {
        warnings.push(format!("frank: warning: {line}"));
    }
    warnings.extend(generation.resource_warnings.iter().cloned());
    warnings.extend(setup.selected_profile().diagnostics);
    subagents.attach_journal(Rc::clone(&session))?;
    subagents.set_gate(Arc::clone(&filter), Arc::clone(&read_scope));
    subagents.set_approval_target(approval_target(
        lane.as_ref().and_then(|lane| lane.approval_target.as_ref()),
        call.approvals.as_ref(),
        &setup,
        &session.borrow().header().id,
    ));
    if let Some(mount) = lane.as_ref().and_then(|lane| lane.msg.as_ref()) {
        subagents.set_mount(Some(mount.clone()));
    }
    if let Some(brief) = lane.as_ref().map(|lane| lane.brief) {
        subagents.set_brief(brief);
    }
    let branch = frank_tool_api::api::BranchMark::default();
    let todo = frank_session::session::todo::TodoList::for_chat(lane.is_some() || call.replaces_lane, session.borrow().header());
    let conflicts = frank_tools::conflict::Conflicts::shared();
    let answers = Arc::new(frank_tools_lanes::answers::AnswerInbox::default());
    // Every session open (new, resume, switch, fork) builds here, so each gets its own log's limit.
    let write_limit = super::freeze::restored(&session.borrow(), cwd)?;
    // The calls an approval let leave the box, one set per session like the `/freeze` limit.
    let released = frank_sandbox::Released::default();
    let command_grants = frank_agent::safety_gate::Grants::default();
    let browser_page = chat_hooks::BrowserPage::default();
    let board_link: frank_lanes::board::Slot = Rc::default();
    if let Some(link) = call
        .lanes
        .borrow()
        .as_ref()
        .and_then(|spawner| spawner.board())
    {
        *board_link.borrow_mut() = Some(link);
    }
    let board = {
        let (parent, caller) = match lane.as_ref().and_then(|lane| lane.board.as_ref()) {
            Some((parent, caller)) => (parent.clone(), caller.clone()),
            None => (root.clone(), root.clone()),
        };
        frank_lanes::board::Mount {
            link: board_link,
            parent,
            lane: caller,
        }
    };
    let shell = Chat::shell_for(
        lane.as_ref().and_then(|lane| lane.shell.clone()),
        session.borrow().path().map(Path::to_path_buf),
    );
    let host = SessionHost {
        no_session: flags.no_session, print: flags.overrides.print,
        session: &session,
        branch: &branch,
        todo: &todo,
        ask: call.ask.as_ref(),
        answers: &answers,
        filter: &filter,
        read_scope: &read_scope,
        session_dir: &dir,
        sessions_root: &sessions_root,
        lane_msg: lane.as_ref().and_then(|lane| lane.msg.as_ref()),
        shell: shell.as_ref(),
        conflicts: &conflicts,
        board: &board,
        write_limit: &write_limit,
        released: &released,
    }
    .build(&setup, &row)?;
    browser_page.set(host.handles.get::<frank_browser::BrowserHost>());
    subagents.set_board(host.services.board.clone());
    let offline = flags.overrides.offline || loaded.settings.offline;
    // A result-check lane keeps its extension registry, but owns no MCP server or tool.
    let result_check = lane.as_ref().is_some_and(|lane| lane.result_check);
    let mut mcp_servers = if result_check {
        frank_mcp::mcp::McpServers::isolated(&root)
    } else {
        frank_mcp::mcp::McpServers::default()
    };
    let mut connected = Vec::new();
    // The frank rows that did not connect, as `(name, reason)`: the registry reports them.
    let mut unconnected: Vec<(String, String)> = Vec::new();
    let mut direct: Vec<Box<dyn AgentTool>> = Vec::new();
    // The seat's `mcpExclude` names servers it does not connect or offer. Empty for no seat.
    let mcp_exclude: &[String] = seat.map_or(&[], |seat| seat.mcp_exclude.as_slice());
    // A kept set of servers connects nothing and stops nothing: the same supervisor and the same
    // children serve the switched session, and only the session they are scoped to changes.
    // A result-check lane judges a result and gets no MCP servers or tools: it neither adopts a
    // kept set nor connects one.
    let mut kept_mcp = if result_check {
        None
    } else {
        reuse.as_mut().and_then(|reuse| reuse.mcp.take())
    };
    // MCP spills are read back through the `artifact://` handle `read` opens, so they go where
    // `read` looks: the `[bash]` spill directory.
    let spill_dir = setup.spill_dir();
    let kernel_lane_folder = crate::write_scope::lane_folder(
        &loaded.settings,
        agent_dir,
        cwd,
        lane.as_ref().and_then(|lane| lane.board.as_ref().map(|(_, id)| id.as_str())),
        lane.as_ref().and_then(|lane| lane.lane_folder.as_deref()),
    );
    let kernel_wrap = crate::write_scope::kernel_wrap(
        lane.is_some(),
        &loaded.settings,
        &setup.global_only.settings,
        seat.map(|seat| seat.name.as_str()),
        cwd,
        &chat_hooks::memo_deny_policy(&generation, &loaded.settings, cwd, agent_dir)?.user_protected(),
        result_check,
        kernel_lane_folder.as_deref(),
    );
    // The user's own Python tools join the configured rows, boxed as an eval kernel is.
    let add_python_tools = |rows: &mut frank_mcp::mcp::config::LoadedMcpConfig| {
        crate::python_tools::add_row(
            rows,
            agent_dir,
            kernel_wrap.clone(),
            &loaded.settings,
            cwd,
            setup.trusted,
        );
    };
    if let Some(kept) = kept_mcp.as_deref_mut() {
        kept.adopt_root(&root);
        connected = kept.connected();
        if let Some(seat) = seat {
            match seat.mcp.as_deref() {
                Some(names) => connected.retain(|server| names.contains(&server.name)),
                None => connected.retain(|server| {
                    server.frank.as_ref().is_none_or(|row| {
                        frank_tool_api::grants::tools_reached(&row.tools, &seat.extension_tools)
                    })
                }),
            }
        }
        connected.retain(|server| !mcp_exclude.contains(&server.name));
        unconnected = frank_mcp::mcp::lock(&kept.unconnected()).clone();
        if !unconnected.is_empty() {
            // Nothing connects here, but a failed row that the config or the seat no longer
            // starts is not listed. A config with errors removes nothing, as `/reload` does.
            let mut now = frank_mcp::mcp::config::load(
                agent_dir,
                setup.project_config().as_deref(),
                &setup.plugin_mcp(&mut Vec::new())?,
                &app.mcp,
            );
            add_python_tools(&mut now);
            if now.errors.is_empty() {
                narrow_to_seat(&mut now, seat, mcp_exclude);
                unconnected.retain(|(name, _)| {
                    now.servers.iter().any(|entry| {
                        entry.name == *name && entry.config.enabled && entry.config.frank.is_some()
                    })
                });
            }
        }
        direct.extend(mcp_tool::direct_tools_of(&connected, &app.mcp, &spill_dir));
    } else if !result_check && flags.overrides.mcp_enabled() {
        let plugins = setup.plugin_mcp(&mut Vec::new())?;
        let mut mcp_config = generation
            .memo
            .mcp
            .get_or_init(|| {
                frank_mcp::mcp::config::load(
                    agent_dir,
                    setup.project_config().as_deref(),
                    &plugins,
                    &app.mcp,
                )
            })
            .clone();
        add_python_tools(&mut mcp_config);
        for missing in narrow_to_seat(&mut mcp_config, seat, mcp_exclude) {
            warnings.push(format!("frank: warning: {missing}"));
        }
        crate::overrides::add_editor_mcp(&mut mcp_config, &flags.overrides.mcp_servers, cwd);
        for error in &mcp_config.errors {
            warnings.push(format!("frank: warning: {error}"));
        }
        if !offline {
            let (servers, found, failures) = frank_mcp::mcp::connect_all(
                &mcp_config,
                &app.mcp,
                loaded.settings.get::<McpSettings>(),
                children_config,
                cwd,
                &root,
            )
            .await;
            for failure in &failures {
                warnings.push(format!("frank: warning: {failure}"));
            }
            unconnected = frank_mcp::mcp::lock(&servers.unconnected()).clone();
            direct.extend(mcp_tool::direct_tools_of(&found, &app.mcp, &spill_dir));
            mcp_servers = servers;
            connected = found;
        }
    }
    let kept_servers = kept_mcp.is_some();
    let mcp_servers = match kept_mcp {
        Some(kept) => std::mem::take(kept),
        None => mcp_servers,
    };
    // A lane gets exactly the extension tools its seat names in `extensionTools`, so a child never
    // carries a grant such as `eval` that its seat file never asked for, and never starts the
    // bundled pieces behind one. The grants are read here because the registry starts a bundled
    // piece only when one of them reaches its tools.
    let grants = match seat {
        Some(seat) => &seat.extension_tools,
        None => &loaded.settings.default_extension_tools,
    };
    let registry = match mcp_servers.supervisor() {
        Some(supervisor) => {
            let daemon = setup.global_only.settings.get::<frank_settings::daemon::DaemonSettings>();
            let daemon_socket = frank_rpc::daemon::DaemonPaths::resolve(&daemon.dir, agent_dir)
                .ok()
                .map(|paths| paths.socket());
            Registry::open(
                &connected,
                &unconnected,
                mcp_servers.unconnected(),
                mcp_servers.live(),
                &loaded.settings,
                RegistryEnv {
                    root_session_id: &root,
                    agent_dir,
                    daemon_socket: daemon_socket.as_deref(),
                    spill_dir: &spill_dir,
                    cwd,
                    supervisor,
                    app,
                    caps: loaded.settings.get::<McpSettings>(),
                    children: children_config,
                    trusted: setup.trusted,
                    kept_servers,
                    grants,
                    kernel_wrap: kernel_wrap.as_ref(),
                },
            )
            .await
        }
        None => Registry::empty(),
    };
    let taken: Vec<&str> = crate::tool_table::names()
        .map(|tool| tool.as_str())
        .chain(direct.iter().map(|tool| tool.definition().name.as_str()))
        .collect();
    registry.resolve_tools(&taken);
    // The resource roots extensions advertise arrive in their handshake, so the seats, skills and
    // prompt templates they supply load here, before the prompt that names them is built.
    // Lanes on one generation add to its roots, never replace them. An install over a generation
    // that arrived after `current` adds that one's roots back.
    let mut wanted = registry.resource_roots();
    while !wanted.is_empty() {
        let current = shared.generation();
        let mut merged = current.extension_roots.to_vec();
        for roots in wanted {
            if !merged.contains(&roots) {
                merged.push(roots);
            }
        }
        if merged.len() == current.extension_roots.len() {
            break;
        }
        let (base, _) = shared.install_with_extension_roots(merged).await?;
        if Arc::ptr_eq(&base, &current) {
            break;
        }
        wanted = base.extension_roots.to_vec();
    }
    let generation = shared.generation();
    // The trunk's tip this session's first tool build resolved, persisted and read back on every
    // rebuild and resume, so a lane checks its landing claim against the run's start, not the
    // trunk now. Only a lane chat runs `yield`; the root passes no claim.
    let lane_depth = lane_run.as_ref().map_or(0, |run| run.depth);
    let landed_base = if lane_depth > 0 {
        let session_file = session.borrow().path().map(Path::to_path_buf);
        let trunk = frank_settings::land::trunk_ref(&setup.loaded.settings);
        session_landed_base(session_file, setup.cwd.clone(), trunk, &mut warnings).await
    } else {
        None
    };
    let claim_repos = setup.loaded.settings.get::<TaskSettings>().claim_repo_paths(&setup.agent_dir)?;
    let last_assistant = frank_tools_lanes::tools::yield_tool::LastAssistantText::new();
    // A resume reuses the prompt its session stored; the session may hold none, which builds fresh.
    let frozen = (matches!(call.reason, SessionStartReason::Resume) || flags.session.is_some())
        .then(|| session.borrow().frozen_prompt())
        .flatten();
    let loaded_rules = super::setup_providers::read_rules(
        &generation,
        lane.as_ref().and_then(|lane| lane.seat),
    )
    .await?;
    let started = session.borrow().header().timestamp.clone();
    // The recorded choices, as the settings now allow them: the gate and the `task` children read the same mode.
    let overrides = flags.overrides.under_settings(setup.loaded.settings.get::<ToolsSettings>().approval_mode);
    let RunSurface {
        definitions,
        jobs,
        prompt,
        kit,
        devices,
        stream,
        fresh,
        browser: _,
    } = lane_surface(
        &generation,
        lane_run.as_ref(),
        lane.as_ref().map(|lane| lane.brief),
        &overrides,
        &row,
        &host,
        &started,
        &subagents,
        call.jobs,
        &last_assistant,
        landed_base,
        claim_repos,
        &root,
        lane.as_ref().and_then(|lane| lane.jobs_journal),
        flags.overrides.plan,
        flags.overrides.vibe,
        !flags.overrides.no_subagents,
        frozen.as_ref(),
        &loaded_rules,
        &mut warnings,
    )?;
    answers.bind_jobs(&jobs);
    let base = if fresh { None } else { frozen };
    let pump = registry.attach(&root);
    *subagents.extensions.borrow_mut() = Some((Rc::clone(&registry), root.clone()));
    direct.extend(root_grants(&registry, &root, grants, &mut warnings));
    filter.retain_injected(&mut direct);
    let reader = seat.is_some_and(|seat| {
        task::is_reader(seat, &loaded.settings.get::<ToolsSettings>().reader_roles)
    });
    if flags.overrides.plan || reader {
        direct.clear();
    }
    let offered = offered_names(&definitions, &direct);
    // Checked here so connected MCP and granted extension tools count as available.
    if let Some(list) = seat.and_then(|seat| seat.tools.as_deref()) {
        let (_, mut missing) = task::seat_tools(crate::tool_table::catalog(), list);
        missing.retain(|entry| {
            !offered
                .iter()
                .any(|name| frank_tool_api::dispatch::glob_matches(entry, name))
        });
        if !missing.is_empty() {
            let name = seat.map_or("", |seat| seat.name.as_str());
            let line = format!(
                "frank: warning: seat {name}: tool {} is not available in Frank",
                missing.join(", ")
            );
            super::setup::report_once(&line);
            warnings.push(line);
        }
    }
    let todo_offered = offered.contains(frank_tools::todo::NAME.as_str());
    if lane.is_some() {
        let mut tools: Vec<String> = offered.iter().cloned().collect();
        tools.sort();
        let skills: Vec<String> = kit
            .as_ref()
            .map_or(generation.skills.as_ref(), |kit| {
                kit.skills.listed.as_slice()
            })
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        session
            .borrow_mut()
            .set_child_composition(frank_session::session::ChildComposition {
                seat: seat.map(|seat| seat.name.clone()),
                provider: row.model.provider.clone(),
                model: row.model.id.clone(),
                tools,
                skills,
                role_sha256: seat.map(|seat| format!("{:x}", Sha256::digest(seat.body.as_bytes()))),
                build_sha: Some(frank_rpc::daemon::build_id().sha.to_owned()),
            });
    }
    let lane_extensions = seat.map(chat_hooks::SeatExtensions::of);
    callers.set_root(chat_hooks::own_caller(
        lane_extensions,
        &loaded.settings,
        offered,
    ));
    Ok(ToolSurface {
        setup,
        shared,
        generation,
        built_stamp,
        lane_seat,
        lane_run,
        session,
        root,
        route,
        row,
        chain,
        thinking,
        asked,
        dir,
        sessions_root,
        cooldown,
        rotation,
        chosen_model,
        warnings,
        offline,
        mcp_servers,
        registry,
        pump,
        callers,
        filter,
        direct,
        lane_extensions,
        branch,
        todo,
        todo_offered,
        conflicts,
        answers,
        board,
        write_limit,
        released,
        grants: command_grants,
        browser_page,
        children,
        jobs,
        last_assistant,
        definitions,
        prompt,
        base,
        fresh,
        devices,
        stream,
    })
}

/// The tool names a session offers the model, after plan mode and reader seats clear theirs.
pub(super) fn offered_names(
    definitions: &[frank_tool_api::api::ToolDefinition],
    direct: &[Box<dyn AgentTool>],
) -> HashSet<String> {
    definitions
        .iter()
        .map(|definition| definition.tool.definition().name.clone())
        .chain(direct.iter().map(|tool| tool.definition().name.clone()))
        .collect()
}

/// Phase 9 of `build_agent`: the permission gate, the hooks and the role hooks the agent runs with.
pub(super) fn wiring(mut tools: ToolSurface, call: &Call<'_>) -> Result<Wiring> {
    let flags = call.flags;
    let Setup {
        cwd,
        agent_dir,
        trusted,
        loaded,
        app,
        kept_providers: _,
        person_disabled_providers: _,
        ..
    } = &*tools.setup;
    let texts = tools.setup.prompt_texts()?;
    let seat = tools.lane_seat.as_ref();
    let root = tools.root.clone();
    let lane_extensions = tools.lane_extensions;
    // The gate answers a `PermissionRequest` only when the main agent's extension hooks are on,
    // the same flag that puts those hooks in `main_agent_hooks`. A seat with `extensionHooks` off
    // still reaches this gate, so it still answers for its own calls.
    let permission = if chat_hooks::extension_hooks_on(lane_extensions, &loaded.settings) {
        tools.registry.permission_hook(&root)
    } else {
        None
    };
    // The `when TOOL:` refuse rules read the tools this session offers, the same set `install` reads.
    let offered = offered_names(&tools.definitions, &tools.direct);
    let policy = chat_hooks::memo_deny_policy(&tools.generation, &loaded.settings, cwd, agent_dir)?
        .offering(&offered);
    let lane_folder = crate::write_scope::lane_folder(
        &loaded.settings,
        agent_dir,
        cwd,
        tools.lane_run.as_ref().and_then(|lane| lane.lane_id.as_deref()),
        tools.lane_run.as_ref().and_then(|lane| lane.lane_folder.as_deref()),
    );
    let policy = chat_hooks::with_lane_root(policy, lane_folder.as_deref());
    let mut approval = loaded.settings.get::<ToolsSettings>().approval.clone();
    if let Some(seat_approval) = seat.and_then(|seat| seat.spec.approval.as_ref()) {
        approval.extend(seat_approval.iter().map(|(tool, policy)| (tool.clone(), *policy)));
    }
    let settings_mode = loaded.settings.get::<ToolsSettings>().approval_mode;
    tools.callers.set_gate(safety_gate(
        &loaded.settings,
        &tools.setup.global_only.settings,
        policy,
        cwd,
        &root,
        flags.overrides.under_settings(settings_mode).approval_mode.unwrap_or(settings_mode),
        approval,
        call.approvals.clone(),
        shared_approvals(
            call.lane.as_ref().and_then(|lane| lane.approval_target.as_ref()),
            call.lane.as_ref().map_or("", |lane| lane.requester),
        ),
        permission,
        super::lane_read_only(tools.lane_run.is_some(), &tools.definitions),
        seat.map(|seat| seat.name.as_str()),
        lane_folder.as_deref(),
        crate::secrets::for_session(loaded.settings.get::<SecretsSettings>(), agent_dir, cwd)?,
        chat_hooks::project_rules(
            &loaded.settings,
            &tools.setup.global_only.settings,
            cwd,
            tools.lane_seat.as_ref(),
            tools.lane_run.is_some(),
            tools.lane_run.as_ref().is_some_and(|lane| lane.result_check),
            &tools.released,
            &tools.grants,
            &tools.browser_page,
            crate::python_tools::offered(&tools.registry, agent_dir),
            lane_folder.as_deref(),
        )?,
    )?);
    let role_warnings = command_hooks::Warnings::default();
    let role_hooks = seat.map(|seat| {
        command_hooks::for_seat(
            seat,
            Duration::from_millis(
                loaded
                    .settings
                    .get::<frank_settings::eval::ExtensionsSettings>()
                    .hook_timeout_ms,
            ),
            loaded
                .settings
                .get::<frank_settings::hooks::HooksSettings>()
                .max_output_bytes,
            Duration::from_millis(
                loaded
                    .settings
                    .get::<frank_settings::hooks::HooksSettings>()
                    .poll_ms
                    .max(1),
            ),
            &root,
            &role_warnings,
        )
    });
    if let Some(role) = role_hooks {
        tools.callers.set_role(role);
    }
    // A print run is a probe, not the root chat: it gets no stop-time todo reminder.
    let reminder = crate::todo_reminder::mount(
        &tools.setup,
        tools.todo_offered && !flags.overrides.print,
        tools.todo.clone(),
        Arc::clone(&tools.children),
        tools.jobs.clone(),
        &texts,
        &tools.session.borrow(),
    )?;
    let todo_start = crate::todo_start::mount(
        loaded.settings.get::<frank_settings::todo::TodoSettings>(),
        tools.todo_offered && !flags.overrides.print,
        tools.todo.clone(),
        &tools.setup,
        &tools.session.borrow(),
    )?;
    let plan = chat_hooks::ToolUseState::new(flags.overrides.plan);
    let tool_use = chat_hooks::tool_use_hooks(
        &loaded.settings,
        agent_dir,
        &tools.setup.cwd,
        tools
            .definitions
            .iter()
            .map(|definition| definition.tool.definition().name.as_str()),
        flags.no_session,
        tools.setup.run_off.print,
        plan.clone(),
    );
    let hooks = main_agent_hooks(
        &tools.registry,
        &root,
        &tools.setup.cwd,
        agent_dir,
        *trusted,
        &app.project_config_dir,
        chat_hooks::extension_hooks_on(lane_extensions, &loaded.settings),
        &plugin_hooks(&tools.generation),
        &loaded
            .settings
            .get::<frank_settings::eval::ExtensionsSettings>()
            .hook_roots,
        &tools.callers,
        &mut tools.warnings,
        reminder.hooks(),
        stop_checks::stop_check_hooks(&tools.setup, &texts, call.lane.is_none() && !flags.overrides.print),
        tool_use,
        &texts,
        &tools.generation,
    );
    let direct = std::mem::take(&mut tools.direct);
    if seat.is_some() {
        tools.warnings.extend(child::drain(&role_warnings));
    }
    let chain_name = Rc::new(RefCell::new(tools.chain.clone()));
    let tool_settings = loaded.settings.get::<ToolsSettings>();
    let lazy = tools.devices.deferred(&tool_settings.lazy, &tool_settings.lane_lazy);
    let write_present = tools
        .definitions
        .iter()
        .any(|definition| definition.tool.definition().name == "write");
    // A frozen prompt already carries the device lines of the build that stored it.
    let mut unfrozen = prompt::PromptSections(Vec::new());
    let mut direct = finish(
        direct,
        &lazy,
        &tools.devices,
        write_present,
        if tools.fresh {
            &mut tools.prompt
        } else {
            &mut unfrozen
        },
        &texts,
    );
    // After `finish`, so a denied name is never mounted as a device that a load could offer.
    direct.extend(tools.filter.refusals(&crate::tool_table::names().collect::<Vec<_>>(), crate::tool_table::catalog()));
    let notices = Rc::new(RefCell::new(Vec::new()));
    Ok(Wiring {
        tools,
        chain_name,
        hooks,
        plan,
        direct,
        notices,
        role_warnings,
        todo_start,
        reminder,
    })
}

/// Phases 10 and 11 of `build_agent`: the agent, its replayed context and the chat that holds them.
pub(super) async fn assemble(wiring: Wiring, call: Call<'_>) -> Result<Chat> {
    let Wiring {
        tools,
        chain_name,
        hooks,
        plan,
        direct,
        notices,
        role_warnings,
        todo_start,
        reminder,
    } = wiring;
    let ToolSurface {
        setup,
        shared,
        generation,
        built_stamp,
        lane_seat,
        lane_run,
        session,
        root,
        route,
        row,
        thinking,
        asked,
        dir,
        sessions_root,
        cooldown,
        rotation,
        chosen_model,
        warnings,
        offline,
        mcp_servers,
        registry,
        pump,
        callers,
        lane_extensions,
        branch,
        todo,
        todo_offered,
        devices,
        conflicts,
        answers,
        board,
        write_limit,
        released,
        grants,
        browser_page,
        children,
        jobs,
        last_assistant,
        definitions,
        prompt,
        base,
        fresh,
        stream,
        ..
    } = tools;
    let Setup {
        cwd,
        app,
        agent_dir,
        loaded,
        kept_providers: _,
        person_disabled_providers: _,
        ..
    } = &*setup;
    let Call {
        account,
        trust_override,
        flags,
        ask,
        approvals,
        task_look,
        reason,
        lanes,
        lane,
        ..
    } = call;
    let mail = match (lane.is_none(), flags.overrides.print) {
        (true, false) => policy::root_mount(&loaded.settings, agent_dir, cwd, &loaded.settings.get::<MsgSettings>().root_name)?,
        (true, true) => policy::print_mount(&loaded.settings, agent_dir, cwd, Some(session.borrow().header().id.as_str()))?,
        (false, _) => None,
    }.map(|mount| Rc::new(MailPointers::new(mount, loaded.settings.get::<MsgSettings>())));
    let inflight = Rc::new(RefCell::new(None));
    let lane_id = Rc::new(RefCell::new(None));
    let step_models = Rc::new(RefCell::new(None));
    let lane_cache_retention = lane_seat.as_ref().and_then(|seat| seat.cache_retention);
    let agent = agent_for(
        &setup,
        &route,
        &chain_name,
        &notices,
        thinking,
        prompt.render(),
        definitions,
        direct,
        Some(background_jobs(
            Arc::clone(&jobs),
            Arc::clone(&children),
            Arc::clone(&answers),
            mail.clone(),
            true,
        )),
        hooks,
        todo_start,
        reminder,
        match lane_seat.as_ref() {
            Some(seat) => Budget::new(
                seat.max_tool_calls,
                tighter(
                    seat.requests,
                    lane.as_ref()
                        .and_then(|lane| lane.budget.requests)
                        .map(|requests| u32::try_from(requests).unwrap_or(u32::MAX)),
                ),
                "the child spent its tool-call budget",
            ),
            None => Budget::unlimited(),
        },
        stream,
        false,
        inflight.clone(),
        lane_id.clone(),
        step_models.clone(),
        lane.is_some(),
        lane_cache_retention,
    )?;
    let stored = base.as_ref().map(stored_tools).transpose()?;
    let exclude = lane_seat
        .as_ref()
        .map(|seat| seat.mcp_exclude.as_slice())
        .unwrap_or(&[]);
    let allow = lane_seat.as_ref().and_then(|seat| seat.mcp.as_deref());
    agent.set_offered(stored.map(|tools| drop_excluded_mcp(tools, exclude, allow)))?;
    // Every assistant message the run ends reaches the `yield` tool, so a bare payload submits the
    // text the child already wrote.
    frank_tools_lanes::tools::yield_tool::record_assistant_text(&agent, &last_assistant);
    let bash_run_bytes = app.tools.byte_cap(
        row_window(&row),
        loaded.settings.get::<BashSettings>().run_context_permille,
        app.compaction.chars_per_token,
    );
    // Nothing appends while this waits: no turn or tool can run before the chat exists.
    let reader = session.borrow().reader()?;
    let context = crate::rpc_port::on_blocking_pool(move || {
        Ok(reader
            .build_session_context_handoff(Some(bash_run_bytes))?
            .messages)
    })
    .await?;
    // What the model was told: the stored front, advanced by the updates the transcript replays after it.
    let delivered = super::chat::Delivered::resumed(base.as_ref(), &prompt, &context);
    agent.replace_messages(context)?;
    // The brief is the journal's first user message, read whole so a compaction that dropped it
    // from the loaded window cannot hide its acceptance lines. The loaded messages cover a lane
    // whose journal has no brief yet. `replace_messages` emits no event, so this runs before the
    // restart note is sent.
    if let Ok(Some(brief)) = session.borrow().original_brief() {
        frank_tools_lanes::tools::yield_tool::seed_brief_text(&last_assistant, &brief);
    }
    frank_tools_lanes::tools::yield_tool::seed_brief(&agent, &last_assistant);
    // The registries name the session this chat runs now, so each job and child it starts records it.
    jobs.set_session(Some(root.clone()));
    children.set_session(Some(root.clone()));
    let chat = Chat {
        advisor: Cell::new(Chat::advisor_for(
            lane.is_none(),
            &flags.overrides,
            &loaded.settings,
            flags.no_session,
        )),
        result_job: RefCell::new(ResultJob::default()),
        held_reply: RefCell::new(Vec::new()),
        agent,
        btw_thread: Rc::new(RefCell::new(summary::BtwThread::default())),
        inflight,
        lane_id,
        step_models,
        row: RefCell::new(row),
        write_limit,
        released,
        grants,
        browser_page,
        thinking: Cell::new(thinking),
        asked: Cell::new(asked),
        lift: Cell::new(None),
        devices: RefCell::new(devices),
        session,
        branch,
        todo,
        asks: RefCell::new(None),
        plan_shown: RefCell::new(None),
        plan_sending: RefCell::new(None),
        plan_wait: RefCell::new(None),
        todo_reminders: loaded
            .settings
            .get::<frank_settings::todo::TodoSettings>()
            .reminders && todo_offered && !flags.overrides.print,
        next_turn: RefCell::new(NextTurn::from_settings(&loaded.settings, false, lane_cache_retention)),
        steer_caps: {
            let daemon = loaded.settings.get::<DaemonSettings>();
            SteerCaps {
                max_count: daemon.max_queued_steers,
                max_bytes: daemon.max_queued_steer_bytes,
                max_image_bytes: daemon.max_queued_steer_image_bytes,
            }
        },
        seen_generation: Cell::new(generation.id),
        built_stamp: Cell::new(built_stamp),
        panel: loaded.settings.get::<PanelSettings>().clone(),
        limits: app.compaction,
        agent_dir: agent_dir.clone(),
        default_model: default_model_for_run(
            &setup,
            loaded,
            app,
            &generation.catalog,
            &generation.accounts,
            generation.disabled_providers(),
        )
        .ok()
        .map(|row| (row.model.provider, row.model.id)),
        followed_default: RefCell::default(),
        off_refusal: Rc::default(),
        shared,
        jobs,
        conflicts,
        answers,
        mail,
        offline,
        mcp: mcp_servers,
        trust_override,
        cwd: cwd.clone(),
        session_dir: dir,
        sessions_root,
        chain: chain_name,
        no_session: flags.no_session,
        lease_session: flags.lease_session,
        model_id: chosen_model,
        warnings: {
            notices.borrow_mut().extend(warnings);
            notices
        },
        settings_notices: RefCell::new(Vec::new()),
        typed_notes: RefCell::new(Vec::new()),
        memory_passes: memory::MemoryPasses::default(),
        ask_labels: Default::default(),
        rewords: Default::default(),
        rebuild_pending: Cell::new(false),
        delivered: RefCell::new(delivered),
        in_turn: Cell::new(false),
        turns_started: Cell::new(0),
        task_look,
        shell: lane.as_ref().and_then(|lane| lane.shell.clone()),
        lane_msg: lane.as_ref().and_then(|lane| lane.msg.clone()),
        lane_brief: lane.as_ref().map(|lane| lane.brief.to_owned()),
        lane_wall_secs: tokio::sync::watch::Sender::new(tighter(
            lane_seat.as_ref().and_then(|seat| seat.wall_secs),
            lane.as_ref().and_then(|lane| lane.budget.wall_secs),
        )),
        lane: lane_run,
        seat_threshold_tokens: lane_seat
            .as_ref()
            .and_then(|seat| seat.compaction_threshold_tokens),
        last_assistant: last_assistant.clone(),
        lane_extensions,
        role_warnings,
        ask,
        approvals,
        overrides: flags.overrides.under_settings(loaded.settings.get::<ToolsSettings>().approval_mode),
        tools: app.tools,
        reload: loaded.settings.reload(),
        plan,
        subagents: Cell::new(!flags.overrides.no_subagents),
        vibe: Cell::new(flags.overrides.vibe),
        fast: Cell::new(false),
        spent_wakes: Rc::new(Cell::new(0)),
        queued_ids: Default::default(),
        queued_seq: Cell::new(0),
        route,
        pending_route: Rc::default(),
        prewalk: RefCell::new(None),
        accounts: RefCell::new(generation.accounts.clone()),
        disabled: RefCell::new(generation.disabled_providers().to_vec()),
        cooldown,
        account: account.map(str::to_owned),
        account_pinned: Cell::new(account.is_some()),
        rotation,
        export_html_name: app.export_html_name.clone(),
        goal: loaded.settings.get::<GoalSettings>().clone(),
        mirror_max_bytes: loaded
            .settings
            .get::<frank_settings::rpc::RpcSettings>()
            .mirror_max_bytes,
        prompt: RefCell::new(prompt),
        run: RefCell::new(None),
        receipt: RefCell::new(None),
        pending_reload: Cell::new(false),
        reload_requested: Cell::new(false),
        applied_flags: Cell::new((flags.overrides.plan, flags.overrides.vibe, !flags.overrides.no_subagents)),
        staged_profile: RefCell::new(None),
        registry,
        root,
        callers,
        children,
        child_probe: RefCell::new(None),
        child_probe_at: Cell::new(None),
        lanes,
        board,
        pump: RefCell::new(Some(pump)),
        fork_copy: None,
    };
    if fresh { chat.freeze()?; }
    chat.session_start(reason).await;
    if lane.is_none() && !safe::active() && let Err(error) = safe::record(&setup.agent_dir, &setup.selected_profile()) {
        chat.warnings.borrow_mut().push(format!("warning: last-good profile not recorded: {error:#}"));
    }
    Ok(chat)
}
