//! `frank schedule`: inspect, add, remove and sync recurring lane schedules. A schedule is either a
//! task row, which spawns a lane, or a command row, which runs a program directly with no agent.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use frank_daemon_control::daemon_out;
use frank_lane_commands::lane_cmd::{self, SpawnOpts};
use frank_lane_commands::lane_out::LaneExit;
use frank_rpc::client::UnixClient;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::schedule::{
    CommandResult, CommandSpec, Schedule, ScheduleAction, ScheduleCmd, Spec,
};
use frank_rpc::commands::spawn_lane::SpawnLaneRequest;
use frank_rpc::protocol::{SCHEDULE, ServerMsg};
use serde::Deserialize;

/// A command row with no `timeout` runs under this limit.
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;

/// `frank schedule add`: add a recurring lane schedule. `every` is whole seconds; `cron` is the
/// five-field UTC spec. The daemon validates either one.
pub async fn add(
    trust_override: Option<bool>,
    every: Option<u64>,
    cron: Option<String>,
    id: Option<String>,
    opts: &SpawnOpts,
) -> ExitCode {
    let spec = match (every, cron) {
        (Some(secs), None) => match interval(secs) {
            Some(spec) => spec,
            None => {
                eprintln!("frank: --every: value overflow");
                return LaneExit::Failed.into();
            }
        },
        (None, Some(expression)) => Spec::Cron { expression },
        _ => {
            eprintln!("frank: schedule add requires exactly one of --every or --cron");
            return LaneExit::Failed.into();
        }
    };
    let request = match lane_cmd::spawn_request(opts) {
        Ok(request) => request,
        Err(message) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
    };
    let action = ScheduleAction::Add {
        id,
        spec,
        spawn: Some(Box::new(request)),
        command: None,
    };
    call_and_print(trust_override, action, opts.json).await
}

/// `frank schedule list`: list recurring lane schedules.
pub async fn list(trust_override: Option<bool>, json: bool) -> ExitCode {
    call_and_print(trust_override, ScheduleAction::List, json).await
}

/// `frank schedule remove`: remove a recurring lane schedule by id.
pub async fn remove(trust_override: Option<bool>, id: &str, json: bool) -> ExitCode {
    let action = ScheduleAction::Remove { id: id.to_owned() };
    call_and_print(trust_override, action, json).await
}

/// The interval of a whole number of seconds, or `None` when it overflows.
fn interval(secs: u64) -> Option<Spec> {
    let every_ms = secs.checked_mul(1000)?;
    Some(Spec::Interval { every_ms })
}

async fn call_and_print(
    trust_override: Option<bool>,
    action: ScheduleAction,
    json: bool,
) -> ExitCode {
    let mut client = match connect(trust_override).await {
        Ok(client) => client,
        Err(code) => return code,
    };
    match call(&mut client, action).await {
        Ok(schedules) => print_schedules(&schedules, json),
        Err(code) => code,
    }
}

/// A connection to a daemon that takes schedules.
async fn connect(trust_override: Option<bool>) -> Result<UnixClient, ExitCode> {
    let (client, negotiated) = lane_cmd::connect(trust_override).await?;
    if !negotiated.capabilities.has(SCHEDULE) {
        eprintln!("frank: the daemon does not take schedules (no capability schedule)");
        return Err(LaneExit::Failed.into());
    }
    Ok(client)
}

async fn call(client: &mut UnixClient, action: ScheduleAction) -> Result<Vec<Schedule>, ExitCode> {
    let op = Op::Schedule(ScheduleCmd { action });
    match lane_cmd::call_on(client, op).await? {
        ServerMsg::Schedules { schedules, .. } => Ok(schedules),
        other => Err(lane_cmd::unexpected(&other)),
    }
}

fn print_schedules(schedules: &[Schedule], json: bool) -> ExitCode {
    let written = if json {
        match serde_json::to_string(schedules) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode schedules: {error}");
                return LaneExit::Failed.into();
            }
        }
    } else {
        let now_ms = frank_types::now_ms();
        schedules.iter().try_for_each(|schedule| {
            let spec_str = match &schedule.spec {
                Spec::Interval { every_ms } => match schedule.clamped_from_ms {
                    Some(from) => {
                        format!("every {}s (clamped from {}s)", every_ms / 1000, from / 1000)
                    }
                    None => format!("every {}s", every_ms / 1000),
                },
                Spec::Cron { expression } => format!("cron '{expression}'"),
            };
            let next_in_secs = schedule.next_due_ms.saturating_sub(now_ms) / 1000;
            let last_lane = schedule.last_lane.as_deref().unwrap_or("-");
            let last_error = schedule.last_error.as_deref().unwrap_or("-");
            let mut text = format!(
                "{}  {}  next in {}s  last {}  failures {}  {}",
                schedule.id,
                spec_str,
                next_in_secs,
                last_lane,
                schedule.consecutive_failures,
                last_error
            );
            if let Some(result) = &schedule.last_result {
                text = format!("{text}  command {}", command_outcome(result));
            }
            daemon_out::line(text)
        })
    };
    daemon_out::code(written, LaneExit::Ok.into())
}

/// The last run of a command row: its exit code (`timeout` or `signal` when it has none), then the last
/// non-blank line of its output.
fn command_outcome(result: &CommandResult) -> String {
    let code = if result.timed_out {
        "timeout".to_owned()
    } else {
        result
            .exit_code
            .map_or_else(|| "signal".to_owned(), |code| code.to_string())
    };
    let line = result
        .output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("-");
    format!("exit {code}: {line}")
}

/// A schedules file: the rows a repository declares, and the `role` and `cwd` of a row that has none.
#[derive(Deserialize)]
struct SchedulesFile {
    #[serde(default)]
    defaults: Defaults,
    schedules: Vec<Declared>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    role: Option<String>,
    cwd: Option<PathBuf>,
}

/// One declared row. Fields other tools read (`script`, `runbook`, `reason`) are ignored here.
#[derive(Deserialize)]
struct Declared {
    /// The schedule id, and the label when `label` is absent.
    name: String,
    every: Option<u64>,
    /// Wins over `every` when a row has both.
    cron: Option<String>,
    role: Option<String>,
    cwd: Option<PathBuf>,
    label: Option<String>,
    /// `KEY=N` entries, as `--budget` takes them.
    #[serde(default)]
    budget: Vec<String>,
    task: Option<String>,
    /// Program and arguments run directly with no agent, when present.
    command: Option<Vec<String>>,
    /// Time limit in seconds for a command row (default 300).
    timeout: Option<u64>,
    /// Exit codes besides 0 this command row treats as success (e.g. [75] for tmp-reclaim).
    #[serde(default)]
    ok_exit: Vec<i32>,
    /// Why the row is kept unregistered. Such a row is listed and never added or replaced.
    off: Option<String>,
}

impl Declared {
    /// What `frank schedule add` would send for this row, or why the row cannot be registered.
    fn registration(
        &self,
        defaults: &Defaults,
    ) -> Result<(Spec, Option<SpawnLaneRequest>, Option<CommandSpec>), String> {
        let spec = match (&self.cron, self.every) {
            (Some(expression), _) => Spec::Cron {
                expression: expression.clone(),
            },
            (None, Some(secs)) => interval(secs).ok_or("every: value overflow")?,
            (None, None) => return Err("no every or cron".to_owned()),
        };
        let cwd = self
            .cwd
            .as_ref()
            .or(defaults.cwd.as_ref())
            .ok_or("no cwd")?;
        // A relative path would name a different directory for each caller.
        if !cwd.is_absolute() {
            return Err(format!("cwd {} is not absolute", cwd.display()));
        }
        let command = match &self.command {
            Some(argv) => {
                if !argv
                    .first()
                    .is_some_and(|program| !program.trim().is_empty())
                {
                    return Err("command needs a program".to_owned());
                }
                let secs = self.timeout.unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS);
                if secs == 0 {
                    return Err("timeout must be at least 1 s".to_owned());
                }
                let timeout_ms = secs.checked_mul(1000).ok_or("timeout: value overflow")?;
                Some(CommandSpec {
                    argv: argv.clone(),
                    cwd: cwd.display().to_string(),
                    timeout_ms,
                    ok_exit: self.ok_exit.clone(),
                })
            }
            None if !self.ok_exit.is_empty() => {
                return Err("ok_exit needs a command".to_owned());
            }
            None => None,
        };
        let spawn = match &self.task {
            Some(task) => Some(self.spawn_request(task, cwd, defaults)?),
            None if command.is_some() => None,
            None => return Err("no task or command".to_owned()),
        };
        Ok((spec, spawn, command))
    }

    /// The spawn a task row registers: a lane that runs `task` in `cwd`.
    fn spawn_request(
        &self,
        task: &str,
        cwd: &Path,
        defaults: &Defaults,
    ) -> Result<SpawnLaneRequest, String> {
        lane_cmd::spawn_request(&SpawnOpts {
            task: task.to_owned(),
            role: self.role.clone().or_else(|| defaults.role.clone()),
            write: false,
            isolated: false,
            shared: false,
            verbatim: false,
            playbook: None,
            parent: None,
            cwd: Some(cwd.to_path_buf()),
            repo: None,
            base: None,
            key: None,
            machine: None,
            label: Some(self.label.clone().unwrap_or_else(|| self.name.clone())),
            thinking: None,
            priority: None,
            profile: None,
            model: None,
            model_for: Vec::new(),
            delegable: None,
            experiment: None,
            arm: None,
            plan: None,
            resume: None,
            budget: self.budget.clone(),
            report_to: None,
            json: false,
        })
    }
}

/// The rows `path` declares. Two rows with one name are refused: they would replace each other. An `off`
/// row with an empty reason is refused too.
fn read_declared(path: &Path) -> Result<SchedulesFile, String> {
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let file: SchedulesFile = toml::from_str(&text).map_err(|error| error.to_string())?;
    let mut names = HashSet::new();
    for row in &file.schedules {
        if !names.insert(row.name.as_str()) {
            return Err(format!("two schedules are named {}", row.name));
        }
        if row.off.as_ref().is_some_and(|why| why.trim().is_empty()) {
            return Err(format!("{}: off needs a reason", row.name));
        }
    }
    drop(names);
    Ok(file)
}

/// The names of the fields in which a live row differs from its declaration, none when they agree.
fn differing(
    live: &Schedule,
    spec: &Spec,
    spawn: &Option<SpawnLaneRequest>,
    command: &Option<CommandSpec>,
) -> serde_json::Result<Vec<String>> {
    let fields = |spawn: &SpawnLaneRequest| {
        let mut spawn = spawn.clone();
        // A fire labels a lane with the schedule id when the row has no label, and sets its own trigger.
        spawn.label.get_or_insert_with(|| live.id.clone());
        spawn.trigger = None;
        serde_json::from_value::<BTreeMap<String, serde_json::Value>>(serde_json::to_value(spawn)?)
    };
    // The daemon raises an interval below its floor and keeps the one it was given beside it.
    let given = match live.clamped_from_ms {
        Some(every_ms) => Spec::Interval { every_ms },
        None => live.spec.clone(),
    };
    let mut names = Vec::new();
    if given != *spec {
        names.push("cadence".to_owned());
    }
    match (&live.command, command) {
        (Some(registered), Some(declared)) => {
            if registered.argv != declared.argv {
                names.push("command".to_owned());
            }
            if registered.cwd != declared.cwd {
                names.push("command.cwd".to_owned());
            }
            if registered.timeout_ms != declared.timeout_ms {
                names.push("command.timeout".to_owned());
            }
            if registered.ok_exit != declared.ok_exit {
                names.push("command.ok_exit".to_owned());
            }
        }
        (None, None) => {}
        _ => names.push("command".to_owned()),
    }
    match (spawn, &live.spawn) {
        (Some(spawn), Some(live_spawn)) => {
            let (declared, registered) = (fields(spawn)?, fields(live_spawn)?);
            let keys: BTreeSet<_> = declared.keys().chain(registered.keys()).collect();
            names.extend(
                keys.into_iter()
                    .filter(|key| declared.get(*key) != registered.get(*key))
                    // `goal` repeats `task`, so one changed text is one name.
                    .filter(|key| *key != "goal" || spawn.task == live_spawn.task)
                    .cloned(),
            );
        }
        (None, None) => {}
        _ => names.push("task".to_owned()),
    }
    Ok(names)
}

/// What `frank schedule sync` was asked to do.
pub struct SyncOpts<'a> {
    pub file: &'a Path,
    /// Add the missing rows.
    pub apply: bool,
    /// With `apply`, also replace the rows that differ.
    pub replace: bool,
    /// The declared rows to look at, all when empty.
    pub only: &'a [String],
}

/// `frank schedule sync`: compare the rows a file declares with the live schedules, one line each, and
/// with `apply` add the missing ones, never an `off` one. A live schedule the file does not name is reported and never removed.
pub async fn sync(trust_override: Option<bool>, opts: &SyncOpts<'_>) -> ExitCode {
    let file = match read_declared(opts.file) {
        Ok(file) => file,
        Err(message) => {
            eprintln!("frank: {}: {message}", opts.file.display());
            return LaneExit::Usage.into();
        }
    };
    if let Some(id) = opts
        .only
        .iter()
        .find(|id| !file.schedules.iter().any(|row| row.name == **id))
    {
        eprintln!(
            "frank: --only {id}: {} declares no such schedule",
            opts.file.display()
        );
        return LaneExit::Usage.into();
    }
    sync_rows(trust_override, &file, opts)
        .await
        .unwrap_or_else(|code| code)
}

async fn sync_rows(
    trust_override: Option<bool>,
    file: &SchedulesFile,
    opts: &SyncOpts<'_>,
) -> Result<ExitCode, ExitCode> {
    let mut client = connect(trust_override).await?;
    let live = call(&mut client, ScheduleAction::List).await?;
    // A reader that closed the pipe does not stop an apply halfway.
    let print = |text: String| {
        daemon_out::settle(daemon_out::line(text))
            .map_err(|error| daemon_out::code(Err(error), LaneExit::Failed.into()))
    };
    let (mut missing, mut different, mut incomplete) = (0, 0, 0);
    let (mut added, mut replaced) = (0, 0);
    for row in &file.schedules {
        if !opts.only.is_empty() && !opts.only.contains(&row.name) {
            continue;
        }
        let id = &row.name;
        let registered = live.iter().find(|schedule| schedule.id == *id);
        if let Some(why) = &row.off {
            let anyway = if registered.is_some() {
                ", but registered"
            } else {
                ""
            };
            print(format!("{id}  off{anyway}: {why}"))?;
            continue;
        }
        let (spec, spawn, command) = match row.registration(&file.defaults) {
            Ok(registration) => registration,
            Err(why) => {
                incomplete += 1;
                let state = if registered.is_some() {
                    "registered"
                } else {
                    missing += 1;
                    "missing"
                };
                print(format!(
                    "{id}  {state}, but its row cannot be registered: {why}"
                ))?;
                continue;
            }
        };
        let add = ScheduleAction::Add {
            id: Some(id.clone()),
            spec: spec.clone(),
            spawn: spawn.clone().map(Box::new),
            command: command.clone(),
        };
        let Some(registered) = registered else {
            missing += 1;
            if opts.apply {
                call(&mut client, add).await?;
                added += 1;
                print(format!("{id}  missing, added"))?;
            } else {
                print(format!("{id}  missing"))?;
            }
            continue;
        };
        let fields = differing(registered, &spec, &spawn, &command).map_err(|error| {
            eprintln!("frank: encode schedule {id}: {error}");
            ExitCode::from(LaneExit::Failed)
        })?;
        if fields.is_empty() {
            print(format!("{id}  registered"))?;
            continue;
        }
        different += 1;
        let fields = fields.join(", ");
        if opts.apply && opts.replace {
            replace(&mut client, registered, add).await?;
            replaced += 1;
            print(format!("{id}  different: {fields}; replaced"))?;
        } else {
            print(format!("{id}  different: {fields}"))?;
        }
    }
    let undeclared: Vec<&str> = live
        .iter()
        .map(|schedule| schedule.id.as_str())
        .filter(|id| !file.schedules.iter().any(|row| row.name == *id))
        .collect();
    if !undeclared.is_empty() {
        print(format!(
            "live but not in the file, never removed: {}",
            undeclared.join(", ")
        ))?;
    }
    print(if opts.apply {
        format!("{missing} missing, {added} added; {different} different, {replaced} replaced")
    } else {
        format!(
            "{missing} missing, {different} different; nothing changed (--apply adds the missing rows)"
        )
    })?;
    let exit = if incomplete == 0 {
        LaneExit::Ok
    } else {
        LaneExit::Failed
    };
    Ok(exit.into())
}

/// Swaps one live row for its declaration. The daemon has no replace, so the old row goes first; it is put
/// back when the daemon refuses the new one.
async fn replace(
    client: &mut UnixClient,
    old: &Schedule,
    add: ScheduleAction,
) -> Result<(), ExitCode> {
    call(client, ScheduleAction::Remove { id: old.id.clone() }).await?;
    let Err(code) = call(client, add).await else {
        return Ok(());
    };
    let restore = ScheduleAction::Add {
        id: Some(old.id.clone()),
        spec: old.spec.clone(),
        spawn: old.spawn.clone().map(Box::new),
        command: old.command.clone(),
    };
    match call(client, restore).await {
        Ok(_) => eprintln!("frank: {}: not replaced, the old schedule is back", old.id),
        Err(_) => eprintln!(
            "frank: {}: not replaced, and the old schedule is gone",
            old.id
        ),
    }
    Err(code)
}
