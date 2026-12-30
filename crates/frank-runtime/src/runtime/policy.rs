//! Loop and hub policy a run is built with: the tool-call limits, the root's granted tools, and the message hub's folders.

use super::*;

/// The loop's tool-call limits from the `[loop]` settings. Validated here rather than at load,
/// so `frank config show` still prints a bad value and a run names the key it came from.
pub fn tool_policy(settings: &frank_settings::Settings) -> Result<ToolPolicy> {
    let limits = settings.get::<frank_settings::loop_settings::LoopSettings>();
    ensure!(
        limits.max_parallel_tool_calls >= 1,
        "loop.maxParallelToolCalls must be at least 1"
    );
    let timeout_secs = limits.tool_timeout_secs;
    ensure!(
        timeout_secs.is_finite() && timeout_secs >= 0.0,
        "loop.toolTimeoutSecs must be a finite number of seconds or more"
    );
    let timeout =
        if timeout_secs > 0.0 {
            Some(Duration::try_from_secs_f64(timeout_secs).map_err(|error| {
                anyhow::anyhow!("loop.toolTimeoutSecs is out of range: {error}")
            })?)
        } else {
            None
        };
    let stop_grace_secs = limits.tool_stop_grace_secs;
    ensure!(
        stop_grace_secs.is_finite() && stop_grace_secs >= 0.0,
        "loop.toolStopGraceSecs must be a finite number of seconds or more"
    );
    let stop_grace = Duration::try_from_secs_f64(stop_grace_secs)
        .map_err(|error| anyhow::anyhow!("loop.toolStopGraceSecs is out of range: {error}"))?;
    let thresholds = &limits.repeat_tool_call_thresholds;
    ensure!(
        thresholds.iter().all(|&threshold| threshold >= 2),
        "loop.repeatToolCallThresholds must hold integers of 2 or more"
    );
    let mut sorted = thresholds.clone();
    sorted.sort_unstable();
    ensure!(
        sorted.windows(2).all(|pair| pair[0] != pair[1]),
        "loop.repeatToolCallThresholds must not repeat a threshold"
    );
    ensure!(
        limits.repeat_call_preview_chars >= 1,
        "loop.repeatCallPreviewChars must be at least 1"
    );
    let steer_poll = Duration::from_millis(limits.steer_poll_ms);
    let interrupt_mode = settings.get::<ChatSettings>().interrupt_mode.into();
    Ok(ToolPolicy {
        max_parallel_calls: limits.max_parallel_tool_calls,
        timeout,
        stop_grace,
        repeat_thresholds: sorted,
        repeat_preview_chars: limits.repeat_call_preview_chars,
        repeat_cycle_longest: settings.get::<ToolsSettings>().repeat_cycle_longest,
        steer_poll,
        interrupt_mode,
    })
}

pub fn root_grants(
    registry: &Registry,
    root: &str,
    grants: &[String],
    warnings: &mut Vec<String>,
) -> Vec<Box<dyn AgentTool>> {
    let (tools, missing) = registry.agent_tools(grants, root);
    warnings.extend(
        missing
            .iter()
            .filter(|name| registry.bun_skip_line(name).is_none())
            .map(|name| format!("main agent: extension tool {name} is not available")),
    );
    tools
}

/// Opens the process-wide hub this run's agents share, when `msg.enabled` is on, and registers the
/// root on it. Once one is installed this opens nothing: the first install wins, so a later open (a
/// daemon loading another worktree) would only leave an unused hub. A failed open is a load error
/// naming the directory: a hub that half-opened would drop mail without saying so.
pub(super) fn install_hub(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    cwd: &Path,
) -> Result<()> {
    if frank_tools_lanes::msg::shared().is_some() {
        return Ok(());
    }
    if let Some(hub) = open_hub(settings, agent_dir, cwd)? {
        frank_tools_lanes::msg::install_shared(hub);
    }
    Ok(())
}

/// Opens the hub for the project at `cwd` and registers its root, without installing it as the
/// process-wide hub. `None` when `msg.enabled` is off. A daemon opens one per project directory and
/// hands each lane a mount on it, so two projects never share mail.
pub fn open_hub(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    cwd: &Path,
) -> Result<Option<Arc<frank_tools_lanes::msg::Hub>>> {
    open_hub_as(settings, agent_dir, cwd, None)
}

/// [`open_hub`] with the id registered as the hub's root: `agent` when one is named, else the
/// settings' `root_name`. Registration keys on the parameter, not the hub's own `root_name`,
/// because `hub_for_dir` returns the hub already open for the directory: a print run that
/// opens its hub second registers its session-scoped id, never the root chat's name.
pub fn open_hub_as(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    cwd: &Path,
    agent: Option<&str>,
) -> Result<Option<Arc<frank_tools_lanes::msg::Hub>>> {
    if !settings.get::<MsgSettings>().enabled {
        return Ok(None);
    }
    let dir = hub_dir(settings, agent_dir, cwd);
    let hub = frank_tools_lanes::msg::hub_for_dir(frank_tools_lanes::msg::HubConfig {
        dir: dir.clone(),
        root_name: agent.unwrap_or(&settings.get::<MsgSettings>().root_name).to_owned(),
        default_room: settings.get::<MsgSettings>().default_room.clone(),
        history_limit: settings.get::<MsgSettings>().history_limit,
        wait_timeout_ms: settings.get::<MsgSettings>().wait_timeout_ms,
    })
    .with_context(|| format!("opening the hub in {}", dir.display()))?;
    let id = agent.unwrap_or(settings.get::<MsgSettings>().root_name.as_str());
    hub.open_agent(id, None, id);
    hub.set_activity(id, "ready");
    Ok(Some(hub))
}

/// The root chat's mount on the hub of its own project directory `cwd`, so its pointer source and
/// `hub` tool read the inboxes its lanes write to. `None` when `msg.enabled` is off.
pub fn root_mount(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    cwd: &Path,
    root_name: &str,
) -> Result<Option<frank_tools_lanes::msg::Mount>> {
    Ok(open_hub(settings, agent_dir, cwd)?.map(|hub| frank_tools_lanes::msg::Mount {
        hub,
        agent: root_name.to_owned(),
    }))
}

/// The mount a print run gets on its project's hub: registered under a session-scoped id
/// (`print-<session id>`, or `print` when the run saves no session), never the root name, so a
/// probe opened in the project directory is not a second root chat and mail addressed to the
/// root does not answer as it. `None` when `msg.enabled` is off.
pub fn print_mount(
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    cwd: &Path,
    session_id: Option<&str>,
) -> Result<Option<frank_tools_lanes::msg::Mount>> {
    let agent = match session_id {
        Some(id) if !id.is_empty() => format!("print-{id}"),
        _ => "print".to_owned(),
    };
    Ok(open_hub_as(settings, agent_dir, cwd, Some(&agent))?.map(|hub| frank_tools_lanes::msg::Mount {
        hub,
        agent,
    }))
}

/// The directory the hub for the project at `cwd` keeps its inboxes in.
pub fn hub_dir(settings: &frank_settings::Settings, agent_dir: &Path, cwd: &Path) -> PathBuf {
    agent_dir
        .join(&settings.get::<MsgSettings>().dir)
        .join(scoped_dir(cwd))
}

/// One folder name for a working directory: `[A-Za-z0-9._-]` kept and every other byte replaced,
/// capped at 80 bytes, then a hash of the full path so two paths that truncate alike never share
/// an inbox folder. The hash is FNV-1a, which does not change between Rust versions or processes.
/// The path hashed is the directory's real path, so one directory is one folder however it is
/// spelled: `/tmp/x` on macOS is the symlink to `/private/tmp/x`, and a lane registered through
/// one spelling is visible to a session opened on the other.
fn scoped_dir(cwd: &Path) -> String {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let full = cwd.to_string_lossy();
    let mut name: String = full
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
                byte as char
            } else {
                '_'
            }
        })
        .collect();
    name.truncate(80);
    format!("{name}-{:016x}", fnv1a_64(full.as_bytes()))
}
