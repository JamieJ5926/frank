//! The #249 summary facts `frank status` prints at a glance: the git verdict of the local
//! `<update.remote>/<update.branch>` ref against the installed build, the running-lane,
//! top-level, refill-target and refill-on/off facts, the live/scratch daemon split, and the
//! landing/install lock holders. Nothing is fetched, so the verdict is only as new as the
//! last fetch. The text summary line and the additive JSON fields both read this module.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use frank_fmt::Running;
use frank_rpc::protocol::{LaneRow, RowKind};
use frank_settings::update::UpdateSettings;
use frank_types::LaneState;

/// `frank status` is called every turn, so its lane read is bounded at this whatever
/// `rpc.callTimeoutSecs` reads, and a timeout at that bound is no answer.
pub(crate) const LANE_READ_LIMIT_SECS: u64 = 5;

/// The lane-read bound of `status::run`: the status-local cap above, never above the caller's
/// `rpc.callTimeoutSecs` limit when one is set.
pub(crate) fn lane_read_limit(call_limit: Option<Duration>) -> Duration {
    call_limit.map_or(Duration::from_secs(LANE_READ_LIMIT_SECS), |limit| {
        limit.min(Duration::from_secs(LANE_READ_LIMIT_SECS))
    })
}

/// Whether `limit` is the status-local cap (so a timeout under it is no answer at 5s).
pub(crate) fn at_lane_read_limit(limit: Duration) -> bool {
    limit == Duration::from_secs(LANE_READ_LIMIT_SECS)
}

/// The git verdict of #249: the local `<update.remote>/<update.branch>` ref against the installed
/// build, mirroring `status_all.rs`'s `install_line`. Nothing is fetched, so the verdict is only
/// as new as the last fetch. `state` is `up-to-date`, `behind`, `differs` or `unknown`; `unknown`
/// also covers an installed sha this repo does not contain.
pub(crate) struct GitVerdict {
    pub(crate) main: Option<String>,
    pub(crate) installed: String,
    pub(crate) behind: Option<u32>,
    pub(crate) state: &'static str,
}

impl GitVerdict {
    pub(crate) fn unknown(installed: String) -> Self {
        GitVerdict { main: None, installed, behind: None, state: "unknown" }
    }

    pub(crate) fn label(&self) -> String {
        match self.state {
            "up-to-date" => "up to date".to_string(),
            "behind" => format!("{} behind", self.behind.unwrap_or(0)),
            "differs" => "differs".to_string(),
            _ => "unknown".to_string(),
        }
    }
}

/// The first 8 characters of a sha, as the summary line prints one.
pub(crate) fn short8(sha: &str) -> String {
    sha.chars().take(8).collect()
}

pub(crate) fn git_verdict(update: &UpdateSettings, agent_dir: &Path) -> GitVerdict {
    let build = frank_rpc::daemon::build_id();
    // Clean installed sha: `build_id().sha` without the `-dirty` suffix a dirty tree adds.
    let installed = build.sha.split('-').next().unwrap_or(build.sha).to_string();
    if update.repo.is_empty() {
        return GitVerdict::unknown(installed);
    }
    // The same resolver `frank update` and `status --all` use for the same setting.
    let repo = match frank_fs::path_utils::resolve_under(agent_dir, update.repo.trim(), "", "update.repo") {
        Ok(repo) => repo,
        Err(_) => return GitVerdict::unknown(installed),
    };
    let remote_ref = format!("{}/{}", update.remote, update.branch);
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let Some(main) = git(&["rev-parse", "--short=8", &remote_ref]).filter(|sha| !sha.is_empty()) else {
        return GitVerdict::unknown(installed);
    };
    // The installed sha itself must resolve in this repo: a count that fails because it is absent
    // here (a foreign checkout named as update.repo) proves nothing about the verdict, so that
    // reads unknown rather than differs. Only when both resolve does a failed count mean the
    // installed build is not in the ref's history, which is differs.
    if git(&["rev-parse", "--verify", &format!("{installed}^{{commit}}")]).is_none() {
        return GitVerdict { main: Some(main), installed, behind: None, state: "unknown" };
    }
    let range = format!("{installed}..{remote_ref}");
    let behind = git(&["rev-list", "--count", &range]).and_then(|text| text.parse::<u32>().ok());
    match behind {
        Some(0) => GitVerdict { main: Some(main), installed, behind: Some(0), state: "up-to-date" },
        Some(count) => GitVerdict { main: Some(main), installed, behind: Some(count), state: "behind" },
        None => GitVerdict { main: Some(main), installed, behind: None, state: "differs" },
    }
}

/// The `frank-daemon` processes counted the way `not_answering` counts them (comm or argv0
/// basename), split into (live, scratch) by each pid's `--agent-dir` argv value: scratch is
/// temp/`/tmp` (`is_scratch`) OR lane-scoped (`is_lane_scoped`, a `lanes/<lane>/...` dir, e.g.
/// a lane-scoped verify daemon under `lanes/<lane>/tmp`); unreadable argv, or no
/// `--agent-dir`, counts as live.
pub(crate) fn daemon_counts() -> (usize, usize) {
    let mut live = 0;
    let mut scratch = 0;
    for entry in frank_proc::process_table::process_table()
        .into_iter()
        .filter(|entry| {
            entry.comm == "frank-daemon"
                || frank_proc::process_table::arg0(entry.pid).as_deref() == Some("frank-daemon")
        })
    {
        let agent_dir = frank_proc::signal_sender::process_argv(entry.pid).and_then(|argv| {
            argv.windows(2)
                .find(|pair| pair[0] == "--agent-dir")
                .map(|pair| PathBuf::from(&pair[1]))
                .or_else(|| {
                    argv.iter()
                        .find_map(|arg| arg.strip_prefix("--agent-dir="))
                        .map(PathBuf::from)
                })
        });
        if agent_dir.is_some_and(|dir| {
            frank_settings::daemon::is_scratch(&dir) || frank_settings::daemon::is_lane_scoped(&dir)
        }) {
            scratch += 1;
        } else {
            live += 1;
        }
    }
    (live, scratch)
}

/// A lock directory from an environment override, or its default when unset or empty.
fn env_dir(name: &str, default: &str) -> PathBuf {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(default), PathBuf::from)
}

/// The state roots a landing or install lock can sit under, in order: the `LAND_STATE` directory
/// when set, the `gate.root` directory, then `data/frank-land` under the agent directory.
fn lock_roots(settings: &frank_settings::Settings, agent_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let land_state = std::env::var_os("LAND_STATE").filter(|value| !value.is_empty());
    if let Some(state) = land_state {
        roots.push(PathBuf::from(state));
    }
    if let Ok(root) = frank_settings::gate::root(settings, agent_dir) {
        roots.push(root);
    }
    roots.push(agent_dir.join("data").join("frank-land"));
    roots
}

/// The alive holder of one lock directory: the pid in its `pid` file, when that pid is alive.
fn lock_pid(dir: &Path) -> Option<i32> {
    let pid: i32 = std::fs::read_to_string(dir.join("pid")).ok()?.trim().parse().ok()?;
    frank_proc::process_groups::process_alive(pid).then_some(pid)
}

/// The first alive lock holder among `dirs`, in order.
pub(crate) fn first_lock_pid(dirs: &[PathBuf]) -> Option<i32> {
    dirs.iter().find_map(|dir| lock_pid(dir))
}

/// The facts of one `frank status` run, read before the lane await: the git verdict, the
/// live/scratch daemon split and the landing/install lock holders. Text prints them under the
/// headline; json carries them too.
pub(crate) struct StatusFacts {
    pub(crate) verdict: GitVerdict,
    pub(crate) daemons_live: usize,
    pub(crate) daemons_scratch: usize,
    pub(crate) landing: Option<i32>,
    pub(crate) install: Option<i32>,
}

/// Read the summary facts: the git verdict, the live/scratch daemon split and the
/// landing/install lock holders, in that order, before any lane await.
pub(crate) fn status_facts(settings: &frank_settings::Settings, update: &UpdateSettings, agent_dir: &Path) -> StatusFacts {
    let verdict = git_verdict(update, agent_dir);
    let (daemons_live, daemons_scratch) = daemon_counts();
    let roots = lock_roots(settings, agent_dir);
    let mut landing_dirs: Vec<PathBuf> = roots.iter().map(|root| root.join("land.lock")).collect();
    landing_dirs.push(env_dir("FRANK_ROOT_LAND_LOCK", "/tmp/root-land.lock"));
    let landing = first_lock_pid(&landing_dirs);
    let mut install_dirs = vec![env_dir("INSTALL_VERIFY_LOCK", "/tmp/install-verify.lock")];
    install_dirs.extend(roots.iter().map(|root| root.join("install.lock")));
    let install = first_lock_pid(&install_dirs);
    StatusFacts { verdict, daemons_live, daemons_scratch, landing, install }
}

/// The summary line's lane segment: `lanes N running, M top-level, target R, refill on/off`,
/// where N is `total`, the running lanes of every project, M the top-level ones among them and
/// R the refill target. With `goal.wanted` (`lanes.runningTarget`) above 0, N reads
/// `N running, M of G on this machine`, followed by `S short` while M, the machine's running count,
/// is under G. `refill` is the settings file's value and `daemon_refill` the daemon's last refill pass value; the printed value is the daemon's when it answered one, else the
/// file's, and a difference appends ` (settings file: on/off)`. No answer keeps `lanes: no answer` unchanged.
pub(crate) fn lanes_segment(total: Option<usize>, top: Option<usize>, target: u32, goal: Goal, refill: bool, daemon_refill: Option<bool>) -> String {
    let effective = daemon_refill.unwrap_or(refill);
    let word = |on: bool| if on { "on" } else { "off" };
    let note = match daemon_refill {
        Some(daemon) if daemon != refill => format!(" (settings file: {})", word(refill)),
        _ => String::new(),
    };
    match (total, top) {
        (Some(total), Some(top)) => {
            let wanted = goal.wanted as usize;
            let against = match (wanted, wanted.saturating_sub(goal.machine)) {
                (0, _) => String::new(),
                (_, 0) => format!(", {} of {wanted} on this machine", goal.machine),
                (_, short) => format!(", {} of {wanted} on this machine, {short} short", goal.machine),
            };
            format!(
                "lanes {} running{}, {} top-level, target {}, refill {}{}",
                total,
                against,
                top,
                target,
                word(effective),
                note
            )
        }
        _ => "lanes: no answer".to_string(),
    }
}

/// The text summary line under the headline: `main <sha|unknown> installed <sha8> (<label>) | <lanes segment> | daemons L live + S scratch | landing <pid|none> | install <pid|none>`.
pub(crate) fn summary_line(facts: &StatusFacts, lanes_segment: &str) -> String {
    format!(
        "main {} installed {} ({}) | {} | daemons {} live + {} scratch | landing {} | install {}",
        facts.verdict.main.as_deref().unwrap_or("unknown"),
        short8(&facts.verdict.installed),
        facts.verdict.label(),
        lanes_segment,
        facts.daemons_live,
        facts.daemons_scratch,
        facts.landing.map_or_else(|| "none".to_string(), |pid| pid.to_string()),
        facts.install.map_or_else(|| "none".to_string(), |pid| pid.to_string()),
    )
}

/// The additive #249 JSON fields: no existing field moves or is renamed. `refill` is the effective
/// value (the daemon's when it answered one, else the settings file's) and `refillFile` the
/// settings file's.
pub(crate) fn facts_json(facts: &StatusFacts, top_level: Option<usize>, refill: bool, daemon_refill: Option<bool>) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("mainSha", serde_json::json!(facts.verdict.main.as_deref())),
        ("installedSha", serde_json::json!(facts.verdict.installed)),
        ("behind", serde_json::json!(facts.verdict.behind)),
        ("behindState", serde_json::json!(facts.verdict.state)),
        ("lanesState", serde_json::json!(if top_level.is_some() { "ok" } else { "no-answer" })),
        ("topLevel", serde_json::json!(top_level)),
        ("refill", serde_json::json!(daemon_refill.unwrap_or(refill))),
        ("refillFile", serde_json::json!(refill)),
        ("daemonCount", serde_json::json!(facts.daemons_live + facts.daemons_scratch)),
        ("daemonsLive", serde_json::json!(facts.daemons_live)),
        ("daemonsScratch", serde_json::json!(facts.daemons_scratch)),
        ("landing", serde_json::json!(facts.landing)),
        ("install", serde_json::json!(facts.install)),
    ]
}

/// `lanes.runningTarget` and what the facts line compares with it.
pub(crate) struct Goal {
    pub(crate) wanted: u32,
    /// [`machine_running`] of every project's rows.
    pub(crate) machine: usize,
}

/// The running lanes of this machine's daemon in every project, the ones it placed on a peer and
/// their children included. A peer's own top-level lanes (`<machine>/<id>`, no parent) are not counted.
pub(crate) fn machine_running(rows: &[LaneRow]) -> usize {
    running(rows).iter().filter(|row| row.parent.is_some() || !row.lane.contains('/')).count()
}

pub(crate) fn running(rows: &[LaneRow]) -> Vec<&LaneRow> {
    rows.iter()
        .filter(|r| r.kind == RowKind::Lane && r.state == LaneState::Running)
        .collect()
}

/// The refill pool's distinct top-level writer units among `running`, the quantity refillTarget caps
/// and goal 1.7 reads.
pub(crate) fn pool_units(running: &[&LaneRow]) -> usize {
    running.iter().filter(|row| row.depth == 0 && row.write && row.branch.is_some()).count()
}

/// The counts above the lane rows: leads (when one runs), units, pool units, then workers, from the
/// count of every project's running lanes and the pool units of the rows listed below it.
/// `frank status` and `frank status --all` both print them, and both print them whether or not
/// the lane list loaded, so the block comes from one function.
pub(crate) fn print_counts(counts: Result<(&Running, usize), &str>) {
    match counts {
        Ok((count, pool_units)) => {
            if count.leads > 0 {
                println!("leads running: {}", count.leads);
            }
            println!("units running: {}", count.units);
            println!("pool units running: {pool_units}");
            println!("workers running: {}", count.workers);
        }
        Err(reason) => {
            println!("leads running: {reason}");
            println!("units running: {reason}");
            println!("pool units running: {reason}");
            println!("workers running: {reason}");
        }
    }
}
