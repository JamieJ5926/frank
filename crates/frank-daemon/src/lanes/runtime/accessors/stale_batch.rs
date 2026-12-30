//! The daemon-owned stale-retry coalescer: a `STALE` refusal is handed here via
//! `LandRequest::stale_hook` and the settle returns at once (an earlier issue, formerly an
//! inline `land-batch.sh` retry inside the settle). Jobs coalesce per repo, run detached
//! under `autoland-retry`, and `stop_stale_batches` (real exits only) persists
//! `cancelled` rows before terming groups. Process-static state, not a runtime field.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use frank_proc::process_groups::{GroupGuard, Pgid, owned, term_group};
use frank_settings::land::LandSettings;
use frank_settings::task::LandingScripts;
use frank_tools_lanes::tools::task::land::{self, StaleJob, StaleRetryHook};
use tokio::process::Command;

use super::super::LaneRuntime;

/// The coalescer hook handed to the land module.
pub(super) const HOOK: Option<StaleRetryHook> = Some(enqueue_stale);

/// One root's queue: runner-alive flag, waiting jobs, their batch id (assigned at
/// enqueue), and clones of the running batch so a stop can persist `cancelled` rows.
#[derive(Clone)]
struct RootState {
    running: bool,
    backlog: Vec<StaleJob>,
    batch_id: String,
    inflight: Vec<StaleJob>,
    inflight_id: String,
}

/// Grace between stop TERM and the watchdog kill.
const STOP_KILL_GRACE_SECS: u64 = 5;

#[derive(Default)]
struct Coalescer {
    roots: HashMap<PathBuf, RootState>,
    stopping: bool,
    seq: u64,
    active: HashMap<String, i32>, // batch id -> running batch process group
}

static COALESCER: std::sync::LazyLock<Mutex<Coalescer>> = std::sync::LazyLock::new(|| {
    Mutex::new(Coalescer {
        roots: HashMap::new(),
        stopping: false,
        seq: 0,
        active: HashMap::new(),
    })
});

fn lock() -> MutexGuard<'static, Coalescer> {
    COALESCER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Interned record path, leaked once per daemon dir.
fn record_path(daemon_dir: &Path) -> &'static Path {
    static INTERNED: OnceLock<Mutex<HashMap<PathBuf, &'static Path>>> = OnceLock::new();
    let wanted = daemon_dir.join("stale-batches.tsv");
    let map = INTERNED.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(path) = map.get(&wanted) {
        return path;
    }
    let leaked: &'static Path = Box::leak(Box::new(wanted.clone()));
    map.insert(wanted, leaked);
    leaked
}

fn sanitise(detail: &str) -> String {
    detail
        .chars()
        .map(|c| {
            if c == '\t' || c == '\r' || c == '\n' || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// One append-only TSV row at `job.record_path`; a failed write is logged, never panicked on.
fn record(job: &StaleJob, state: &str, batch: &str, detail: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!(
        "{secs}\t{state}\t{}\t{}\tbatch={batch}\t{}\n",
        job.sha,
        job.branch,
        sanitise(detail)
    );
    if let Some(parent) = job.record_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&job.record_path)
    {
        Ok(mut file) => {
            if let Err(error) = file.write_all(line.as_bytes()) {
                eprintln!(
                    "frank-daemon: stale-batch record write failed for {}: {error}",
                    job.record_path.display()
                );
            }
        }
        Err(error) => eprintln!(
            "frank-daemon: stale-batch record open failed for {}: {error}",
            job.record_path.display()
        ),
    }
    eprintln!(
        "frank-daemon: stale-batch {state} sha={} batch={batch}",
        job.sha
    );
}

/// The tail of a batch run's output for a failed row: the last `n` lines, flattened.
fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(n);
    sanitise(&lines[from..].join(" "))
}

/// Refuse new batches, persist `cancelled` for inflight+queued jobs synchronously (exec
/// discards the runner first), term active groups, and arm a detached watchdog that
/// escalates to KILL after the grace. Real exits only — never `begin_stop`: a refused
/// handover reopens admission and must not kill batches.
pub(crate) fn stop_stale_batches() {
    let (pgids, pending): (Vec<i32>, Vec<(StaleJob, String)>) = {
        let mut held = lock();
        if held.stopping {
            return;
        }
        held.stopping = true;
        let pgids: Vec<i32> = held.active.values().copied().collect();
        let mut pending = Vec::new();
        for state in held.roots.values_mut() {
            let id = state.inflight_id.clone();
            pending.extend(state.inflight.drain(..).map(move |job| (job, id.clone())));
            let queued: Vec<StaleJob> = std::mem::take(&mut state.backlog);
            pending.extend(queued.into_iter().map(|job| (job, state.batch_id.clone())));
        }
        (pgids, pending)
    };
    for (job, id) in &pending {
        record(job, "cancelled", id, "daemon stopping");
    }
    for pgid in &pgids {
        if let Some(pgid) = Pgid::new(*pgid as u32) {
            term_group(pgid);
        }
    }
    // Detached watchdog per group (a thread would block/exec-discard): the shell captures
    // the leader's start tick pre-sleep and kills only while it still matches.
    for pgid in pgids {
        let script = format!(
            "tick=$(awk '{{print $22}}' /proc/{pgid}/stat 2>/dev/null); sleep {STOP_KILL_GRACE_SECS}; [ -n \"$tick\" ] && [ \"$(awk '{{print $22}}' /proc/{pgid}/stat 2>/dev/null)\" = \"$tick\" ] && kill -9 -{pgid} 2>/dev/null; exit 0"
        );
        match std::process::Command::new("sh")
            .args(["-c", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                if let Err(error) = std::thread::Builder::new().spawn(move || {
                    let _ = child.wait();
                }) {
                    eprintln!("frank-daemon: stale-batch stop watchdog reaper thread failed for {pgid}: {error}");
                }
            }
            Err(error) => eprintln!("frank-daemon: stale-batch stop watchdog spawn failed for {pgid}: {error}"),
        }
    }
}

/// Whether any stale batch is queued or running (the idle path holds the daemon for it).
pub(crate) fn has_pending_stale() -> bool {
    let held = lock();
    !held.active.is_empty()
        || held
            .roots
            .values()
            .any(|state| state.running || !state.backlog.is_empty())
}

/// Admit stale batches again; the pair of [`stop_stale_batches`].
pub(crate) fn resume_stale_batches() {
    lock().stopping = false;
}

/// Queue one stale head; the returned preview names its batch.
fn coalesce_key(root: &Path) -> PathBuf {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(root)
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let common = PathBuf::from(text.trim());
            if common.is_absolute() {
                common
            } else {
                root.join(common)
            }
        }
        _ => root.to_path_buf(),
    }
}

fn enqueue_stale(job: StaleJob) -> Result<String, String> {
    let root = coalesce_key(&job.root);
    let start_runner;
    let reply = {
        let mut held = lock();
        if held.stopping {
            return Err("daemon stopping: stale batch not started".to_owned());
        }
        held.seq += 1;
        let preview = format!("batch-{}", held.seq);
        let state = held.roots.entry(root.clone()).or_insert(RootState {
            running: false,
            backlog: Vec::new(),
            batch_id: String::new(),
            inflight: Vec::new(),
            inflight_id: String::new(),
        });
        if state.batch_id.is_empty() {
            state.batch_id = preview.clone();
        }
        let preview = state.batch_id.clone();
        record(&job, "queued", &preview, "");
        state.backlog.push(job);
        start_runner = !state.running;
        if start_runner {
            state.running = true;
        }
        format!("queued-{preview}")
    };
    if start_runner {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let scope = std::fs::canonicalize(&root)
                    .unwrap_or_else(|_| root.clone())
                    .to_string_lossy()
                    .into_owned();
                handle.spawn(owned(scope, "autoland-retry".to_owned(), run_root(root)));
            }
            Err(error) => {
                let mut held = lock();
                if let Some(state) = held.roots.get_mut(&root) {
                    state.running = false;
                }
                return Err(format!(
                    "no runtime to run the stale batch on {root:?}: {error}"
                ));
            }
        }
    }
    Ok(reply)
}

/// One batch invocation's result, before per-head parsing.
struct BatchOutcome {
    code: Option<i32>,
    text: String,
    overran: bool,
    batch_timeout: Duration,
    stopping: bool, // a stop landed during this batch: unlanded heads read `cancelled`
    start_error: Option<String>,
}

/// Runner for one root: drain the backlog into batches until empty.
async fn run_root(root: PathBuf) {
    loop {
        let (jobs, batch_id, stopping) = {
            let mut held = lock();
            let Some(state) = held.roots.get_mut(&root) else {
                break;
            };
            if state.backlog.is_empty() {
                state.running = false;
                break;
            }
            let jobs = std::mem::take(&mut state.backlog);
            let batch_id = std::mem::take(&mut state.batch_id);
            state.inflight = jobs.clone();
            state.inflight_id = batch_id.clone();
            let stopping = held.stopping;
            (jobs, batch_id, stopping)
        };
        if stopping {
            continue;
        }
        for job in &jobs {
            record(job, "running", &batch_id, "");
        }
        // Run root: the `.git` key's parent only when it holds a `.git` entry (a
        // separate-git-dir common dir is also named `.git`, under an unrelated parent);
        // else a surviving job root, with FRANK_REPO set to it for the lander's resolution.
        let named_git_dir = root.file_name().is_some_and(|n| n == ".git");
        let parent = named_git_dir
            && root.parent().is_some_and(|p| {
                root.file_name()
                    .is_some_and(|name| p.join(name).exists())
            });
        let parent = parent.then(|| root.parent().map(Path::to_path_buf)).flatten();
        let run_root_for = parent
            .clone()
            .or_else(|| jobs.iter().map(|job| job.root.clone()).find(|r| r.exists()))
            .unwrap_or_else(|| jobs[0].root.clone());
        let frank_repo = parent.is_none().then(|| run_root_for.clone());
        let outcome = run_batch(&run_root_for, frank_repo.as_deref(), &jobs, &batch_id).await;
        // A mid-batch stop already persisted `cancelled` rows and drained inflight.
        let ours = {
            let mut held = lock();
            let ours = held
                .roots
                .get_mut(&root)
                .is_some_and(|state| !state.inflight.is_empty());
            if ours {
                if let Some(state) = held.roots.get_mut(&root) {
                    state.inflight.clear();
                }
            }
            ours
        };
        if ours {
            for job in &jobs {
                let (state, detail) = head_outcome(job, &outcome);
                record(job, state, &batch_id, &detail);
            }
        }
    }
}

/// One head's outcome: trust its per-head `LANDED` line (a mixed batch exits nonzero in
/// aggregate) and require no `LEFT OUT` line; anything ambiguous is `failed`.
fn head_outcome(job: &StaleJob, outcome: &BatchOutcome) -> (&'static str, String) {
    let landed = !outcome.overran
        && outcome.start_error.is_none()
        && has_verdict(&outcome.text, "LANDED", &job.sha, &job.branch)
        && !has_verdict(&outcome.text, "LEFT OUT", &job.sha, &job.branch);
    if landed {
        return ("landed", String::new());
    }
    if outcome.stopping {
        return ("cancelled", "daemon stopping".to_owned());
    }
    let mut detail = String::new();
    if let Some(error) = &outcome.start_error {
        detail.push_str(&format!("could not start: {error}"));
    } else if outcome.overran {
        detail.push_str(&format!(
            "timeout after {}s",
            outcome.batch_timeout.as_secs()
        ));
    } else {
        match outcome.code {
            Some(code) => detail.push_str(&format!("exit={code}")),
            None => detail.push_str("killed or never ran"),
        }
    }
    let tail = tail_lines(&outcome.text, 8);
    if !tail.is_empty() {
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str(&tail);
    }
    ("failed", detail)
}

/// Whether `text` carries a `<word> <sha> <branch>` line for this head (`word` may be two
/// tokens). The sha token must equal the queued sha or be a short prefix of it (a batch
/// may print an abbreviation); a 4-char floor keeps a stray token from matching.
fn has_verdict(text: &str, word: &str, sha: &str, branch: &str) -> bool {
    let want: Vec<&str> = word.split_whitespace().collect();
    text.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() > want.len() + 1
            && fields[..want.len()] == want[..]
            && (fields[want.len()] == sha || (fields[want.len()].len() >= 4 && sha.starts_with(&fields[want.len()])))
            && fields[want.len() + 1] == branch
    })
}

/// Run one coalesced batch; timeout is the longest job timeout.
async fn run_batch(root: &Path, frank_repo: Option<&Path>, jobs: &[StaleJob], batch_id: &str) -> BatchOutcome {
    let first = &jobs[0];
    let script = if Path::new(&first.batch_script).is_absolute() {
        PathBuf::from(&first.batch_script)
    } else {
        root.join(&first.batch_script)
    };
    let timeout = jobs.iter().map(|job| job.timeout).max().unwrap_or(Duration::ZERO);
    // Exclude `=` branches from this spawn only (a pair-only script misreads their pin);
    // peers run, and the excluded heads read failed from the missing verdict.
    let runnable: Vec<&StaleJob> = jobs.iter().filter(|job| !job.branch.contains('=')).collect();
    if runnable.is_empty() {
        return BatchOutcome {
            code: None,
            text: String::new(),
            overran: false,
            batch_timeout: timeout,
            stopping: lock().stopping,
            start_error: Some("branch contains '='; not auto-retried".to_owned()),
        };
    }
    let mut args: Vec<String> = runnable
        .iter()
        .map(|job| format!("origin/{}", job.branch))
        .collect();
    args.push("--name".to_owned());
    args.push(format!("autoland-retry-{batch_id}"));
    // Pin twice: bare positional shas, then branch=sha pairs (an older script reads only
    // pairs; the current one accepts both, pairs parsing on the last `=`).
    let expect_shas = [
        runnable.iter().map(|job| job.sha.clone()).collect::<Vec<_>>().join(" "),
        runnable.iter().map(|job| format!("{}={}", job.branch, job.sha)).collect::<Vec<_>>().join(" "),
    ]
    .join(" ");
    // Env union; a head deferring install wins. Per-head LAND_KIND/LAND_TRANSCRIPT never
    // merge (one batch env would land every head under the last job's kind/transcript).
    let mut env: Vec<(String, String)> = Vec::new();
    let mut defer_install = false;
    for job in jobs {
        for (key, value) in &job.extra_env {
            if key == "LAND_INSTALL" && value == "0" {
                defer_install = true;
            }
            if matches!(key.as_str(), "LAND_KIND" | "LAND_TRANSCRIPT") {
                continue;
            }
            match env.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value.clone(),
                None => env.push((key.clone(), value.clone())),
            }
        }
    }
    if defer_install {
        match env.iter_mut().find(|(k, _)| k == "LAND_INSTALL") {
            Some(slot) => slot.1 = "0".to_owned(),
            None => env.push(("LAND_INSTALL".to_owned(), "0".to_owned())),
        }
    }

    if let Some(repo) = frank_repo {
        match env.iter_mut().find(|(k, _)| k == "FRANK_REPO") {
            Some(slot) => slot.1 = repo.to_string_lossy().into_owned(),
            None => env.push(("FRANK_REPO".to_owned(), repo.to_string_lossy().into_owned())),
        }
    }
    match env.iter_mut().find(|(k, _)| k == "LAND_EXPECT_SHAS") {
        Some(slot) => slot.1 = expect_shas.clone(),
        None => env.push(("LAND_EXPECT_SHAS".to_owned(), expect_shas)),
    }
    let mut command = Command::new(&script);
    command
        .args(&args)
        .current_dir(root)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .process_group(0)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return BatchOutcome {
                code: None,
                text: String::new(),
                overran: false,
                batch_timeout: timeout,
                stopping: lock().stopping,
                start_error: Some(error.to_string()),
            };
        }
    };
    let Some(pgid) = child.id().and_then(Pgid::new) else {
        let text = "the spawned batch has no process id".to_owned();
        let _ = child.kill().await;
        return BatchOutcome {
            code: None,
            text,
            overran: false,
            batch_timeout: timeout,
            stopping: lock().stopping,
            start_error: Some("no process id".to_owned()),
        };
    };
    let mut guard = GroupGuard::track(pgid);
    // Register, then re-check stopping: a stop that landed between spawn and registration
    // terms this group now that its pgid is known, instead of missing the batch entirely.
    let stop_now = {
        let mut held = lock();
        held.active.insert(batch_id.to_owned(), pgid.get());
        held.stopping
    };
    let mut termed_for_stop = false;
    if stop_now {
        term_group(pgid);
        termed_for_stop = true;
    }
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    let (code, text, overran) = match tokio::time::timeout(timeout, &mut wait).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.trim().is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(stderr.trim_end());
            }
            (out.status.code(), text, false)
        }
        Ok(Err(error)) => (None, error.to_string(), false),
        Err(_) => {
            // Term first and read what the batch printed before the cut, as the one-head
            // lander's timeout path does, so the EXIT trap can release its lock. The grace
            // is a small slice of the deadline, not another full deadline: the configured
            // value is the execution bound, not the first of three intervals.
            term_group(pgid);
            let grace = timeout / 10;
            let late = match tokio::time::timeout(grace, &mut wait).await {
                Ok(Ok(out)) => {
                    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !stderr.trim().is_empty() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(stderr.trim_end());
                    }
                    text
                }
                _ => String::new(),
            };
            guard.stop_stragglers(grace).await;
            (None, late, true)
        }
    };
    {
        let mut held = lock();
        held.active.remove(batch_id);
        termed_for_stop = termed_for_stop || held.stopping;
    }
    BatchOutcome {
        code,
        text,
        overran,
        batch_timeout: timeout,
        stopping: termed_for_stop,
        start_error: None,
    }
}

impl LaneRuntime {
    /// The `LandRequest` for `task`'s landing, with its stale record path.
    pub(in crate::lanes::runtime) fn land_request_stale<'a>(
        &self,
        task: &str,
        transcript: Option<&'a Path>,
        review: &'a land::ReviewRule,
        scripts: &'a LandingScripts,
        trunk: &'a str,
        write: bool,
    ) -> Result<land::LandRequest<'a>, &'static str> {
        Ok(land::LandRequest {
            kind: land::playbook_kind(task),
            transcript,
            review,
            gates: land::playbook_gates(
                &land::brief_of(task, transcript),
                &self.generation.setup.selected_profile(),
            ),
            scripts,
            trunk,
            write,
            stale_timeout: Duration::from_secs(self.settings.get::<LandSettings>().command_timeout_secs),
            stale_hook: HOOK,
            stale_record: Some(record_path(&self.daemon_dir)),
        })
    }
}

pub(crate) use super::stale_batch_close::close_stale_landed;
