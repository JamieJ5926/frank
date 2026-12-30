//! Probe for the jobs persist/review fixes (F1 adopted cancel, F2 immediate kill of a
//! fast-exiting child, F3 persist service surviving `discard_journal`, F4 persist zombie
//! projections).
//!
//! Two-process design, driven by subcommand argv[1] and scratch dir argv[2]:
//!   jobs_persist_probe f2f3 <dir>        F2 loop + F3 + F4 in this process
//!   jobs_persist_probe start-sleep <dir> start `sleep 30`, write f1.ready, then
//!                                        process::exit(0) to simulate daemon death
//!   jobs_persist_probe adopt-kill <dir>  poll f1.ready, adopt the journaled job,
//!                                        kill it, and require cancelled == true
//!   jobs_persist_probe f1child <dir>     single-process reap race: `mem::forget` the first
//!                                        registry, re-adopt in a second one in the same
//!                                        process, kill, require cancelled == true (x5)
//! The previous in-process F1 flaked: `mem::forget` left the leaked supervisor racing the
//! adopted one in the same runtime. Separate processes cannot. F1C keeps that race on
//! purpose: either leader_end outcome (reaped 137 flagged signalled, or ECHILD -1 after the
//! leaked supervisor reaps) must classify as cancelled.
//!
//! F4 also requires the dead leader's captured exit file (`137 s`).
//!
//! Prints `PROBE-PASS`/`PROBE-FAIL` for the f2f3, adopt-kill and f1child modes and exits 0
//! iff the mode passed. Driven by tests/pack/jobs_persist_review_fixes.sh, which builds
//! and runs this. Before-trace on 8b02eb7b: F1 exited 137, F2 cancelled, F3 killed. After:
//! all pass. Round-2 findings (run.rs:268 cancel-arm race, run.rs:346 adopted signalled
//! classification, journal.rs:339 persist zombie projections) are covered by F2 x10, F1C
//! x5 and F4 respectively. Round-3: the exit file carries its normal/signalled flag, so a leaked
//! supervisor's `137 s` reaped by the adopter classifies as cancelled (F1C); `journal_pgids` no
//! longer drops the dead persist record, and `waited_job_pgids` captures its status first (F4).
#![allow(unused_extern_crates)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{Duration, Instant};

use frank_proc::process_groups::{Pgid, kill_group};
use frank_sandbox::SandboxMode;
use frank_tools::jobs::{
    JobOutcome, JobRequest, Jobs, JobsConfig, ServiceMode, discard_journal, journal_pgids,
    waited_job_pgids,
};
use tokio_util::sync::CancellationToken;

fn config(arg_dir: &Path) -> JobsConfig {
    // Field values follow crates/frank-runtime/src/runtime/setup.rs (JobsConfig build).
    // poll_interval_ms is raised to 100 (probe-only): it widens the F2 window where the
    // leader has exited normally but the supervisor's wait is not yet processed, so kill
    // sets the token and skips the signal for the dead leader.
    JobsConfig {
        max_jobs: 200,
        max_lines: 2000,
        output_max_bytes: 100_000,
        poll_interval_ms: 100,
        adopted_poll_ms: 50,
        adopted_reap_grace_ms: 500,
        cancel_settle_secs: 5.0,
        wait_default_secs: 30.0,
        wait_max_secs: 600.0,
        kill_grace_ms: 500,
        default_timeout_secs: 0.0,
        proc_headroom: 0,
        tool_nice: 0,
        capture_dir: arg_dir.join("jobs"),
        capture_extension: ".log".to_owned(),
        owner: arg_dir.to_path_buf(),
    }
}

fn request(command: &str, cwd: &Path, stdin: bool) -> JobRequest {
    JobRequest {
        command: command.to_owned(),
        raw_command: command.to_owned(),
        shell: PathBuf::from("/bin/sh"),
        shell_flag: "-c".to_owned(),
        cwd: cwd.to_path_buf(),
        env: Vec::new(),
        unset: Vec::new(),
        timeout: None,
        handover_on_timeout: false,
        stdin,
        proc_headroom: 0,
        tool_nice: 0,
        read_chunk_bytes: 8192,
        sandbox: frank_sandbox::Sandbox::new(SandboxMode::Off, cwd, &[], false),
        settle: None,
        uncounted: false,
        pty: None,
        suppress: false,
    }
}

async fn outcome_of(jobs: &Jobs, id: &str) -> Option<JobOutcome> {
    jobs.outcome(id).await.ok()
}

/// Polls `outcome(id)` until it no longer reads running (`exit_code` set, timed out or
/// cancelled), up to `secs`. Returns the last reading.
async fn settled_outcome(jobs: &Jobs, id: &str, secs: u64) -> Option<JobOutcome> {
    let token = CancellationToken::new();
    let _ = tokio::time::timeout(
        Duration::from_secs(secs),
        jobs.settle_until(id, &token),
    )
    .await;
    outcome_of(jobs, id).await
}

/// F2: an immediate kill of a fast-exiting child must report its exit code, not cancelled.
/// `exec /usr/bin/true` replaces the shell, so no EXIT-trap exit file is left; /bin/true
/// does not exist on macOS.
async fn case_f2(arg_dir: &Path) -> bool {
    let jobs = Jobs::new(config(arg_dir));
    let mut all_pass = true;
    for i in 0..10 {
        let id = match jobs.start(request("exec /usr/bin/true", arg_dir, false)).await {
            Ok(id) => id,
            Err(error) => {
                println!("F2[{i}] start failed: {error:#}");
                all_pass = false;
                continue;
            }
        };
        // Finding 2 window: cancel after the exec'd leader has exited normally (so kill
        // skips its signal for a dead leader) but around its wait being processed. With
        // poll_interval_ms=100 a 30ms sleep lands reliably in that window; the old code
        // read the missing EXIT-trap file as cancellation.
        tokio::time::sleep(Duration::from_millis(30)).await;
        if let Err(error) = jobs.kill(&id) {
            println!("F2[{i}] kill failed: {error:#}");
            all_pass = false;
            continue;
        }
        let out = settled_outcome(&jobs, &id, 5).await;
        let (code, cancelled) = match &out {
            Some(o) => (o.exit_code, o.cancelled),
            None => (None, false),
        };
        println!(
            "F2[{i}] exit_code={code:?} cancelled={cancelled} timed_out={:?}",
            out.as_ref().map(|o| o.timed_out)
        );
        if !(code == Some(0) && !cancelled) {
            all_pass = false;
        }
    }
    all_pass
}

fn journal_pgid_and_output(journal: &Path) -> Option<(u32, PathBuf)> {
    let text = std::fs::read_to_string(journal).ok()?;
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let (Some(pgid), Some(output)) = (
            value.get("pgid").and_then(serde_json::Value::as_u64),
            value.get("output").and_then(serde_json::Value::as_str),
        ) {
            return Some((pgid as u32, PathBuf::from(output)));
        }
    }
    None
}

fn process_alive(pgid: i32) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pgid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// F3: a persist service survives its registry dropping and its journal being discarded.
async fn case_f3(arg_dir: &Path) -> bool {
    let journal = arg_dir.join("f3.journal.jsonl");
    let jobs3 = Jobs::with_journal(config(arg_dir), journal.clone());
    let started = jobs3.start_service(
        "persist-probe",
        request("sleep 30", arg_dir, true),
        ServiceMode::Persist,
    );
    let summary = match started.await {
        Ok(s) => s,
        Err(error) => {
            println!("F3 start_service failed: {error:#}");
            return false;
        }
    };
    let capture_initial = summary.output_path.clone();
    frank_tools::jobs::flush_journals();
    // Drop keeps a persist service running and its journal retained (store.rs Drop).
    drop(jobs3);
    let Some((pgid, capture)) = journal_pgid_and_output(&journal) else {
        println!("F3 no pgid/output record parseable from journal {}", journal.display());
        return false;
    };
    println!(
        "F3 pgid={pgid} capture={} initial_capture={}",
        capture.display(),
        capture_initial.display()
    );
    discard_journal(&journal, arg_dir);
    let alive = process_alive(pgid as i32);
    let journal_text = std::fs::read_to_string(&journal).unwrap_or_default();
    let journal_kept = journal.exists() && journal_text.contains("persist");
    let capture_kept = capture.exists();
    println!("F3 alive={alive} journal={journal_kept} capture={capture_kept}");
    // Cleanup: SIGKILL the group directly; no registry owns it any more.
    if let Some(group) = Pgid::new(pgid) {
        kill_group(group);
    } else {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-9", &format!("-{}", pgid as i32)])
            .status();
    }
    // Give the kernel a moment so the group is gone before the probe exits.
    tokio::time::sleep(Duration::from_millis(200)).await;
    alive && journal_kept && capture_kept
}

/// F4: a dead persist leader leaves both projections, so the child reaper can reap its
/// zombie. The leader is this process's child: after the registry holding its supervisor is
/// forgotten and replaced, SIGKILLing the leader leaves a zombie nobody waitpids here, which
/// is exactly the retained-persist-record case of journal.rs:339. The zombie stays until
/// this probe exits; that is fine.
async fn case_f4(arg_dir: &Path) -> bool {
    let dir = arg_dir.join("f4-journals");
    if let Err(error) = std::fs::create_dir_all(&dir) {
        println!("F4 cannot create {}: {error:#}", dir.display());
        return false;
    }
    // `journal_records` reads only `*.json` files, as the daemon's journal dirs hold.
    let journal = dir.join("f4.journal.json");
    let jobs4 = Jobs::with_journal(config(arg_dir), journal.clone());
    let started = jobs4.start_service(
        "persist-zombie-probe",
        request("exec sleep 300", arg_dir, true),
        ServiceMode::Persist,
    );
    if let Err(error) = started.await {
        println!("F4 start_service failed: {error:#}");
        return false;
    }
    frank_tools::jobs::flush_journals();
    // Forget the registry so its supervisor settles into a dropped Weak and never reaps the
    // leader in this process; the leader remains our unwaited child.
    std::mem::forget(jobs4);
    // No second registry: an adopted supervisor here would reap the leader itself and
    // race the projection capture under test. The daemon's idle child reaper is the
    // counterpart in production; here the unwaited zombie is ours alone.
    let Some((pgid, output)) = journal_pgid_and_output(&journal) else {
        println!("F4 no pgid record parseable from journal {}", journal.display());
        return false;
    };
    // The projections read a directory; this journal lives directly in it.
    let waited_before = waited_job_pgids(&dir).contains(&(pgid as i32));
    let journal_before = journal_pgids(&dir).contains(&(pgid as i32));
    if let Some(group) = Pgid::new(pgid) {
        kill_group(group);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let waited_after = waited_job_pgids(&dir).contains(&(pgid as i32));
    let journal_after = journal_pgids(&dir).contains(&(pgid as i32));
    println!(
        "F4 waited_before={waited_before} journal_before={journal_before} waited_after={waited_after} journal_after={journal_after}"
    );
    // Status capture: before `waited_job_pgids` dropped the dead-persist record, it recorded the
    // leader's waitid status in the exit file; we SIGKILLed the leader, so it must read 137 signalled.
    // Parsed by hand: `read_exit` is `pub(super)` inside frank-tools and not reachable from here.
    let exit_path = {
        let mut path = output.as_os_str().to_owned();
        path.push(".exit");
        PathBuf::from(path)
    };
    let exit_text = std::fs::read_to_string(&exit_path).unwrap_or_default();
    let exit_parsed = exit_text.split_whitespace().collect::<Vec<_>>();
    let exit_ok = exit_parsed.len() == 2
        && exit_parsed[0].parse::<i32>() == Ok(137)
        && exit_parsed[1] == "s";
    println!("F4 exit_file={} exit_ok={exit_ok}", exit_text.trim());
    waited_before && journal_before && !waited_after && journal_after && exit_ok
}

/// F1C: single-process reap race. The first registry is forgotten, so its leaked supervisor
/// may reap the leader; the second registry adopts the same journaled job in this process.
/// Either leader_end outcome must classify the kill as cancelled.
async fn case_f1child(arg_dir: &Path) -> bool {
    let mut all_pass = true;
    for rep in 0..5 {
        let journal = arg_dir.join(format!("f1c{rep}.journal.jsonl"));
        let jobs1 = Jobs::with_journal(config(arg_dir), journal.clone());
        let id = match jobs1.start(request("exec sleep 300", arg_dir, false)).await {
            Ok(id) => id,
            Err(error) => {
                println!("F1C[{rep}] start failed: {error:#}");
                all_pass = false;
                continue;
            }
        };
        frank_tools::jobs::flush_journals();
        std::mem::forget(jobs1);
        let jobs2 = Jobs::with_journal(config(arg_dir), journal.clone());
        let Some(summary) = jobs2
            .summaries()
            .into_iter()
            .find(|s| s.id == id && s.running)
        else {
            println!("F1C[{rep}] no running adopted job {id} in summaries");
            all_pass = false;
            continue;
        };
        if let Err(error) = jobs2.kill(&summary.id) {
            println!("F1C[{rep}] kill failed: {error:#}");
            all_pass = false;
            continue;
        }
        let out = settled_outcome(&jobs2, &summary.id, 8).await;
        let (code, cancelled) = match &out {
            Some(o) => (o.exit_code, o.cancelled),
            None => (None, false),
        };
        println!("F1C[{rep}] cancelled={cancelled} exit_code={code:?}");
        if !cancelled {
            all_pass = false;
        }
    }
    all_pass
}

async fn case_f2f3(arg_dir: &Path) -> bool {
    let f2 = case_f2(arg_dir).await;
    let f3 = case_f3(arg_dir).await;
    let f4 = case_f4(arg_dir).await;
    f2 && f3 && f4
}

/// F1 first process: start `sleep 30`, journal it, announce readiness, then exit at once.
/// `process::exit(0)` runs no destructors, so nothing kills the job's group on the way out;
/// the sleep reparents to init, exactly as after a daemon death. The job is not killed.
async fn start_sleep(arg_dir: &Path) {
    let journal = arg_dir.join("f1.journal.jsonl");
    let jobs = Jobs::with_journal(config(arg_dir), journal);
    let id = match jobs.start(request("sleep 30", arg_dir, false)).await {
        Ok(id) => id,
        Err(error) => {
            println!("F1 start failed: {error:#}");
            exit(1);
        }
    };
    frank_tools::jobs::flush_journals();
    // fs::write is an unbuffered syscall sequence: the record is on disk before we exit.
    if let Err(error) = std::fs::write(arg_dir.join("f1.ready"), format!("{id}\n")) {
        println!("F1 cannot write f1.ready: {error:#}");
        exit(1);
    }
    println!("READY id={id}");
    let _ = std::io::stdout().flush();
    std::process::exit(0);
}

/// F1 second process: adopt the journaled job (the adopted leader is not our child, so a
/// gone leader reads as the -1 sentinel) and kill it; cancellation must report cancelled.
async fn case_adopt_kill(arg_dir: &Path) -> bool {
    let ready = arg_dir.join("f1.ready");
    let began = Instant::now();
    while !ready.exists() {
        if began.elapsed() > Duration::from_secs(10) {
            println!("F1 f1.ready never appeared in {}", arg_dir.display());
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let journal = arg_dir.join("f1.journal.jsonl");
    let jobs = Jobs::with_journal(config(arg_dir), journal);
    let Some(summary) = jobs.summaries().into_iter().find(|s| s.running) else {
        println!("F1 no running adopted job in summaries");
        return false;
    };
    let id = summary.id.clone();
    println!("F1 adopted id={id}");
    if let Err(error) = jobs.kill(&id) {
        println!("F1 kill failed: {error:#}");
        return false;
    }
    let out = settled_outcome(&jobs, &id, 8).await;
    let (code, cancelled, timed_out) = match &out {
        Some(o) => (o.exit_code, o.cancelled, o.timed_out),
        None => (None, false, false),
    };
    println!("F1 cancelled={cancelled} exit_code={code:?} timed_out={timed_out}");
    if out.as_ref().is_none_or(|o| o.running()) {
        let _ = jobs.kill_and_settle(&id).await;
    }
    cancelled
}

fn main() {
    let mut args = std::env::args();
    let _ = args.next();
    let (Some(mode), Some(arg_dir)) = (args.next(), args.next()) else {
        eprintln!(
            "usage: jobs_persist_probe <f2f3|start-sleep|adopt-kill|f1child> <scratch-dir>"
        );
        exit(2);
    };
    let arg_dir = PathBuf::from(arg_dir);
    if let Err(error) = std::fs::create_dir_all(&arg_dir) {
        eprintln!("cannot create {}: {error}", arg_dir.display());
        exit(2);
    }
    // Same pattern as crates/frank-ai-scripted/examples/prove.rs: a current-thread
    // runtime under a LocalSet, block_on from a plain main. frank-runtime has no
    // `rt-multi-thread` feature wiring to copy; tokio macros are available but the
    // LocalSet pattern is the one existing examples use.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("runtime failed: {error}");
            exit(2);
        });
    let local = tokio::task::LocalSet::new();
    let dir = arg_dir.clone();
    let is_start_sleep = mode == "start-sleep";
    let pass = local.block_on(&runtime, async move {
        match mode.as_str() {
            "f2f3" => case_f2f3(&dir).await,
            "start-sleep" => {
                start_sleep(&dir).await;
                false // unreachable: start_sleep exits the process
            }
            "adopt-kill" => case_adopt_kill(&dir).await,
            "f1child" => case_f1child(&dir).await,
            other => {
                println!("unknown mode {other}");
                false
            }
        }
    });
    if is_start_sleep {
        // Unreachable unless start_sleep returned without exiting.
        println!("PROBE-FAIL");
        exit(1);
    }
    if pass {
        println!("PROBE-PASS");
        exit(0);
    }
    println!("PROBE-FAIL");
    exit(1);
}
