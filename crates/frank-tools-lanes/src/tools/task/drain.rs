//! The auto-land drain queue: heads that become ready together land through one batch
//! drain, and a drain lead cancelled while waiting still refuses its own head on the
//! issue it names. A child module of `land`, declared there as `mod drain`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::process::Command;

use super::{
    BATCH_DROPPED, LandedInputs, Landing, StaleRetryHook, branches_at, issue_comments, landed,
    print_issue_comment, refused, refused_maybe_landed, run_with_args,
};

/// Comments the refusal of `sha` on each issue its commits name with `fixes #` or `refs #`, so the
/// issue says why its work did not land. The commits are those of `sha` not on `trunk`. Only the refusal is posted here: the lander posts the
/// landed comment itself. Each git and gh call is cut at `limit`, so a hung network call cannot hold
/// the settle open.
pub(super) async fn comment_refused(cwd: &Path, sha: &str, reason: &str, limit: Duration, trunk: &str) {
    let sha8 = sha.get(..8).unwrap_or(sha);
    let log = match bounded_output(
        Command::new("git")
            .args(["log", "--format=%B", &format!("{trunk}..{sha}")])
            .current_dir(cwd),
        limit,
    )
    .await
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        Ok(out) => {
            eprintln!(
                "frank-daemon: issue comment: git log for {sha8} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return;
        }
        Err(error) => {
            eprintln!("frank-daemon: issue comment: git log for {sha8} failed: {error}");
            return;
        }
    };
    let first = reason.lines().next().unwrap_or("");
    let body = format!("Refused {sha8}: {first}");
    for n in named_issues(&log) {
        let err = match bounded_output(
            Command::new("gh")
                .args(["issue", "comment", &n.to_string(), "--body", &body])
                .current_dir(cwd),
            limit,
        )
        .await
        {
            Ok(out) if out.status.success() => {
                eprintln!("frank-daemon: issue comment: #{n} refused {sha8}");
                continue;
            }
            Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            Err(error) => error,
        };
        eprintln!("frank-daemon: issue comment: #{n} failed {sha8}: {err}");
    }
}

/// `command`'s output, or an error once `limit` passes. The child is killed when the wait ends.
async fn bounded_output(
    command: &mut Command,
    limit: Duration,
) -> Result<std::process::Output, String> {
    command.kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(out) => out.map_err(|error| error.to_string()),
        Err(_) => Err(format!("did not answer in {}s", limit.as_secs())),
    }
}

/// The issue numbers that `fixes #<n>` or `refs #<n>` name in `log`, case-insensitively, sorted and
/// without repeats. The keyword must not follow a letter, so `prefixes #3` names nothing.
fn named_issues(log: &str) -> Vec<u64> {
    let lower = log.to_ascii_lowercase();
    let mut issues = Vec::new();
    for keyword in ["fixes #", "refs #"] {
        for (at, _) in lower.match_indices(keyword) {
            if lower[..at].chars().next_back().is_some_and(char::is_alphabetic) {
                continue;
            }
            let digits: String = lower[at + keyword.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(n) = digits.parse() {
                issues.push(n);
            }
        }
    }
    issues.sort_unstable();
    issues.dedup();
    issues
}

/// How a set of queued heads is landed. With a present `tools/land-batch.sh`, two or more heads go
/// through that script, and so does a batch when a queued head's own repository has
/// `task.carGated` on: that head skipped its own gate and is gated once in the autoland car.
/// Anything else is the one-head `tools/land-branch.sh` path, including a tree whose batch script
/// has not landed yet.
#[derive(Debug, PartialEq, Eq)]
enum AutolandRoute {
    Batch,
    Single,
}

fn autoland_route(script_present: bool, heads: usize, car_gated: bool) -> AutolandRoute {
    if script_present && (heads >= 2 || car_gated) {
        AutolandRoute::Batch
    } else {
        AutolandRoute::Single
    }
}

/// The branch name a batch passes for one sha: the unit branch when one exists, otherwise the
/// first branch at that sha. `frank/lane/` is the lane worktree, not the head the failure names.
fn pick_branch(branches: &[String]) -> Option<String> {
    branches
        .iter()
        .find(|branch| !branch.starts_with("frank/lane/"))
        .or_else(|| branches.first())
        .cloned()
}

/// `origin/<branch>` args in ready order, the order `land-batch.sh` merges.
fn batch_ref_args(branches: &[String]) -> Vec<String> {
    branches
        .iter()
        .map(|branch| format!("origin/{branch}"))
        .collect()
}

fn batch_failed_line(branch: &str, batch_text: &str) -> String {
    format!("autoLand: batch failed for {branch}; landing one at a time\n{batch_text}")
}

struct Waiter {
    sha: String,
    picked: String,
    car_gated: bool,
    extra_env: Vec<(String, String)>,
    timeout: Duration,
    stale_timeout: Duration,
    stale_hook: Option<StaleRetryHook>,
    stale_record: Option<PathBuf>,
    root: PathBuf,
    trunk: String,
    reply: tokio::sync::oneshot::Sender<Landing>,
}

struct AutolandGate {
    queue: Vec<Waiter>,
    draining: bool,
}

fn autoland_gate() -> &'static Mutex<AutolandGate> {
    static GATE: OnceLock<Mutex<AutolandGate>> = OnceLock::new();
    GATE.get_or_init(|| {
        Mutex::new(AutolandGate {
            queue: Vec::new(),
            draining: false,
        })
    })
}

static BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

fn lock_gate() -> std::sync::MutexGuard<'static, AutolandGate> {
    autoland_gate()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Queues this head, then the first caller drains every head queued in this process, in the
/// order they became ready. A yield before the take lets a settle already running on the runtime
/// enqueue, which is the queue the user asked for: heads sit together instead of each landing alone.
pub(super) async fn enqueue_and_drain(
    root: &Path,
    sha: &str,
    extra_env: Vec<(&str, &str)>,
    timeout: Duration,
    stale_timeout: Duration,
    stale_hook: Option<StaleRetryHook>,
    stale_record: Option<&Path>,
    scripts: &frank_settings::task::LandingScripts,
    trunk: &str,
) -> Landing {
    let branches = branches_at(root, sha).await;
    if branches.is_empty() {
        return refused(format!(
            "autoLand: no branch in {root:?} has head {sha}, so nothing landed"
        ));
    }
    if scripts.lander.is_empty() {
        return refused("autoLand: task.landScript is not set, so nothing landed".to_owned());
    }
    let lander = root.join(&scripts.lander);
    if !lander.is_file() {
        return refused(format!(
            "autoLand: {} is missing, so nothing landed",
            lander.display()
        ));
    }
    let Some(picked) = pick_branch(&branches) else {
        return refused(format!(
            "autoLand: no branch in {root:?} has head {sha}, so nothing landed"
        ));
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let waiter = Waiter {
        sha: sha.to_owned(),
        picked,
        car_gated: scripts.car_gated,
        extra_env: extra_env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
        timeout,
        stale_timeout,
        stale_hook,
        stale_record: stale_record.map(Path::to_path_buf),
        root: root.to_owned(),
        trunk: trunk.to_owned(),
        reply: tx,
    };
    // Stash this call's comment inputs before queueing: once the lead takes this waiter into a
    // batch, the guard can no longer answer it, and a cancellation drops `land_env` before its
    // refusal comment. The stash is cleared as the first batch is taken for dispatch, or
    // when the queue empties.
    let stash = LeadComment {
        root: root.to_owned(),
        sha: sha.to_owned(),
        timeout,
        trunk: trunk.to_owned(),
    };
    let lead = {
        let mut gate = lock_gate();
        gate.queue.push(waiter);
        if gate.draining {
            false
        } else {
            gate.draining = true;
            true
        }
    };
    if lead {
        // Cancel drops this future (the task tool's select, or a spent call budget). The flag
        // lives in a process static, so a lead that vanishes must clear it and answer whoever is
        // still queued, or the next auto-land waits forever on a reply nobody sends.
        let mut guard = DrainGuard {
            armed: true,
            lead: Some(stash),
        };
        tokio::task::yield_now().await;
        loop {
            let batch = {
                let mut gate = lock_gate();
                if gate.queue.is_empty() {
                    gate.draining = false;
                    guard.armed = false;
                    guard.lead = None;
                    None
                } else {
                    Some(take_same_root(&mut gate.queue))
                }
            };
            let Some(batch) = batch else {
                break;
            };
            if batch.is_empty() {
                continue;
            }
            // Dispatching is the point of no return: the lander may land the head, so a drain
            // dropped from here stays comment-free like `BATCH_DROPPED`. Clearing the
            // stash here keeps a cancel during dispatch from posting a refusal for a landed head.
            guard.lead = None;
            let root = batch[0].root.clone();
            let lines = dispatch(&root, &batch, scripts, &mut print_issue_comment).await;
            for (waiter, landing) in batch.into_iter().zip(lines) {
                let _ = waiter.reply.send(landing);
            }
        }
    }
    rx.await
        .unwrap_or_else(|_| refused_maybe_landed(BATCH_DROPPED.to_owned()))
}

/// The lead head's `comment_refused` inputs, stashed in the guard before dispatch. `root` is the
/// repository the queued waiter's own `land_env` runs against, so the comment reads the same log
/// it would have read itself.
struct LeadComment {
    root: PathBuf,
    sha: String,
    timeout: Duration,
    trunk: String,
}

/// Clears `draining` if the lead future is dropped before it finishes. Disarmed on the normal
/// empty-queue exit, which already cleared the flag under the same lock.
struct DrainGuard {
    armed: bool,
    /// The lead's comment inputs while no batch has dispatched yet. Present only before dispatch:
    /// cleared as the first batch is taken for dispatch, and when the queue empties.
    lead: Option<LeadComment>,
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let left = {
            let mut gate = lock_gate();
            gate.draining = false;
            std::mem::take(&mut gate.queue)
        };
        // A queued head never reached a batch, so no lander runs for it: it is refused for certain and commented.
        for waiter in left {
            let _ = waiter.reply.send(refused(
                "autoLand: queue dropped before its batch ran".to_owned(),
            ));
        }
        // The lead's own waiter was taken into a local batch, so the loop above cannot answer it,
        // and its `land_env` frame is gone with this future. A stash still present means no batch
        // dispatched, so the lander never ran: post the lead's refusal the way a queued peer's
        // `land_env` does. An already-dispatched batch leaves no stash and stays
        // comment-free (`BATCH_DROPPED`, `may_have_landed = true`).
        if let Some(lead) = self.lead.take() {
            tokio::spawn(async move {
                comment_refused(
                    &lead.root,
                    &lead.sha,
                    "autoLand: queue dropped before its batch ran",
                    lead.timeout,
                    &lead.trunk,
                )
                .await;
            });
        }
    }
}

/// Heads for one repository, in queue order. A different root stays queued for its own drain.
fn take_same_root(queue: &mut Vec<Waiter>) -> Vec<Waiter> {
    let Some(root) = queue.first().map(|waiter| waiter.root.clone()) else {
        return Vec::new();
    };
    let mut mine = Vec::new();
    let mut rest = Vec::new();
    for waiter in queue.drain(..) {
        if waiter.root == root {
            mine.push(waiter);
        } else {
            rest.push(waiter);
        }
    }
    *queue = rest;
    mine
}

async fn dispatch(
    root: &Path,
    waiters: &[Waiter],
    scripts: &frank_settings::task::LandingScripts,
    emit: &mut (dyn FnMut(&str) + Send),
) -> Vec<Landing> {
    let script = root.join(&scripts.batch);
    let picked: Vec<String> = waiters.iter().map(|waiter| waiter.picked.clone()).collect();
    // Every waiter in a batch shares one repository root (`take_same_root` groups by root), so
    // the first waiter's own value is that repository's `task.carGated`, not the lead's.
    let car_gated = waiters[0].car_gated;
    if autoland_route(script.is_file(), waiters.len(), car_gated) == AutolandRoute::Single {
        let mut lines = Vec::with_capacity(waiters.len());
        for waiter in waiters {
            lines.push(land_one(root, waiter, scripts, emit).await);
        }
        return lines;
    }
    let mut args = batch_ref_args(&picked);
    let seq = BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    args.push("--name".to_owned());
    args.push(format!("autoland-{seq}"));
    let timeout = waiters
        .iter()
        .map(|waiter| waiter.timeout)
        .max()
        .unwrap_or(timeout_floor());
    let install = shared_install(waiters);
    let mut env: Vec<(&str, &str)> = install
        .as_ref()
        .map(|value| vec![("LAND_INSTALL", value.as_str())])
        .unwrap_or_default();
    if car_gated {
        env.push(("LAND_CAR_GATED", "1"));
    }
    let command_text = format!("{} {}", scripts.batch, args.join(" "));
    let verdict = run_with_args(&script, root, &args, &env, timeout, command_text).await;
    for line in issue_comments(&verdict.text) {
        emit(line);
    }
    if verdict.lands() {
        let text = verdict.to_string();
        return waiters
            .iter()
            .map(|waiter| Landing::Landed {
                sha: waiter.sha.clone(),
                text: text.clone(),
            })
            .collect();
    }
    let failed = verdict.to_string();
    // A batch cut at its timeout may already have pushed: no head is run again or plainly refused.
    if verdict.overran {
        return waiters
            .iter()
            .map(|_| refused_maybe_landed(failed.clone()))
            .collect();
    }
    let mut landings = Vec::with_capacity(waiters.len());
    for waiter in waiters {
        let note = batch_failed_line(&waiter.picked, &failed);
        landings.push(match land_one(root, waiter, scripts, emit).await {
            Landing::Landed { sha, text } => Landing::Landed {
                sha,
                text: format!("{note}\n{text}"),
            },
            Landing::Refused {
                reason,
                text,
                may_have_landed,
                status,
            } => Landing::Refused {
                reason,
                text: format!("{note}\n{text}"),
                may_have_landed,
                status,
            },
        });
    }
    landings
}

fn timeout_floor() -> Duration {
    Duration::from_secs(1)
}

/// `0` when any head asked to defer the install. A mixed batch must not install: `frank update`
/// re-execs the daemon image, and a settle still inside `land_deferred` is on that image.
/// Unset means every head is a root-chat land, which installs.
fn shared_install(waiters: &[Waiter]) -> Option<String> {
    let defer = waiters.iter().any(|waiter| {
        waiter
            .extra_env
            .iter()
            .any(|(key, value)| key == "LAND_INSTALL" && value == "0")
    });
    defer.then(|| "0".to_owned())
}

async fn land_one(
    root: &Path,
    waiter: &Waiter,
    scripts: &frank_settings::task::LandingScripts,
    emit: &mut (dyn FnMut(&str) + Send),
) -> Landing {
    let env: Vec<(&str, &str)> = waiter
        .extra_env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    landed(LandedInputs {
        root,
        sha: &waiter.sha,
        extra_env: &env,
        timeout: waiter.timeout,
        stale_timeout: waiter.stale_timeout,
        stale_hook: waiter.stale_hook,
        stale_record: waiter.stale_record.as_deref(),
        scripts,
        trunk: &waiter.trunk,
        emit,
    })
    .await
}
