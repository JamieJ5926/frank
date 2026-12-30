//! Gate harness for `tests/gate/drain-cancel-comment.sh` (an earlier issue).
//!
//! Drives the real `land::land` entry point on two scratch heads: the first
//! becomes the drain lead and blocks inside the stub lander, the second
//! queues behind it, then the lead future is aborted mid-drain. The shell
//! driver asserts on the stub `gh` log that both issues got a Refused comment.

use std::path::{Path, PathBuf};
use std::time::Duration;

use frank_loader::playbook_header::SeatGates;
use frank_settings::task::LandingScripts;
use frank_tools_lanes::tools::task::land::{land, LandRequest, ReviewRule};

async fn wait_for(path: &Path, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    path.exists()
}

async fn wait_for_notes(repo: &Path, sha: &str, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        let shown = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["notes", "--ref=frank-review", "show", sha])
            .output();
        if shown.map(|o| o.status.success()).unwrap_or(false) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    // <repo> <sha31> <sha32> <scratch>
    let repo = PathBuf::from(&args[1]);
    let sha31 = args[2].clone();
    let sha32 = args[3].clone();
    let scratch = PathBuf::from(&args[4]);

    let review = ReviewRule {
        seat: "reviewer".to_owned(),
        // The scratch heads run no verifier child, so an empty seat name matches none.
        verifier: String::new(),
        // The scratch commits touch no crate and no UI path, so the hold reads
        // NotNeeded ("no crate touched") for both heads.
        base: "main".to_owned(),
        paths: Vec::new(),
        findings_bytes: 4096,
        archive: None,
        archive_error: None,
    };
    let scripts = LandingScripts {
        lander: "tools-stub-land.sh".to_owned(),
        // Present in the scratch repo, so `land_env` takes the
        // `enqueue_and_drain` queue. A lone head still routes Single inside
        // `dispatch` (the batch script runs only for two or more heads).
        batch: "tools-stub-batch.sh".to_owned(),
        car_gated: false,
        project: None,
    };

    let timeout = Duration::from_secs(120);
    let retry = Duration::from_secs(120);

    // Lead: an earlier issue. It takes the queue alone, so its batch holds only itself and
    // `dispatch` blocks in the stub lander.
    let lead_repo = repo.clone();
    let lead_review = review.clone();
    let lead_scripts = LandingScripts {
        lander: scripts.lander.clone(),
        batch: scripts.batch.clone(),
        car_gated: scripts.car_gated,
        project: None,
    };
    let lead_sha = sha31.clone();
    let lead_scratch = scratch.clone();
    let lead = tokio::spawn(async move {
        let mut out = format!("READY {lead_sha}\n");
        let req = LandRequest {
            kind: "mechanical",
            transcript: None,
            review: &lead_review,
            gates: SeatGates::default(),
            scripts: &lead_scripts,
            trunk: "main",
            write: true,
            stale_timeout: retry,
            stale_hook: None,
            stale_record: None,
        };
        land(&lead_repo, &mut out, &req, timeout).await;
        eprintln!("harness: lead land() returned");
        let _ = std::fs::write(lead_scratch.join("lead-done"), out);
    });

    // Wait until the stub lander is running: the lead is provably inside its
    // drain, in `dispatch`, with the queue empty behind it.
    if !wait_for(&scratch.join("lander-started"), 60).await {
        eprintln!("harness: lander never started");
        std::process::exit(2);
    }
    let _ = std::fs::write(scratch.join("lead-blocked"), "");

    // Peer: an earlier issue. `draining` is held by the lead, so the peer enqueues as a
    // non-lead and waits on its reply channel.
    let peer_repo = repo.clone();
    let peer_review = review.clone();
    let peer_scripts = LandingScripts {
        lander: scripts.lander.clone(),
        batch: scripts.batch.clone(),
        car_gated: scripts.car_gated,
        project: None,
    };
    let peer_task_sha = sha32.clone();
    let peer_scratch = scratch.clone();
    let _peer = tokio::spawn(async move {
        let mut out = format!("READY {peer_task_sha}\n");
        let req = LandRequest {
            kind: "mechanical",
            transcript: None,
            review: &peer_review,
            gates: SeatGates::default(),
            scripts: &peer_scripts,
            trunk: "main",
            write: true,
            stale_timeout: retry,
            stale_hook: None,
            stale_record: None,
        };
        land(&peer_repo, &mut out, &req, timeout).await;
        eprintln!("harness: peer land() returned");
        let _ = std::fs::write(peer_scratch.join("peer-done"), out);
    });

    // The peer's frank-review note proves its hold passed; `record_pass`
    // precedes `enqueue_and_drain`. A short beat lets it take the queue.
    if !wait_for_notes(&repo, &sha32, 60).await {
        eprintln!("harness: peer review hold never passed");
        lead.abort();
        let _ = std::fs::write(scratch.join("release"), "");
        std::process::exit(2);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Cancel the lead mid-drain: dropping its future drops the `DrainGuard`,
    // which answers the queued peer with a certain refusal. The peer's
    // `land_env` then posts the peer's Refused comment. #130 is that the
    // cancelled lead posts its own Refused comment on an earlier issue too.
    lead.abort();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let peer_done = wait_for(&scratch.join("peer-done"), 60).await;
    if !peer_done {
        eprintln!("harness: peer never finished after lead cancel");
        let _ = std::fs::write(scratch.join("release"), "");
        std::process::exit(2);
    }

    // Release any stub lander still blocked, and give a cancellation fix that
    // posts the lead's comment from a spawned task a moment to land it.
    let _ = std::fs::write(scratch.join("release"), "");
    tokio::time::sleep(Duration::from_secs(1)).await;
    println!("harness: done");
}
