#![allow(unused_crate_dependencies)]
//! Compares two builds of frank on a growing transcript: per-turn agent allocation
//! (`transcript_alloc`) and turn-50 peak RSS of 50 chained `frank -p ... -c` runs against a mock
//! openai-completions server. Usage:
//! `transcript_bench --before <dir> --after <dir> --pairs N`, each dir holding `frank` and
//! `examples/transcript_alloc` (a cargo `target/release`).
//!
//! Source: `crates/frank-ai-anthropic/tests/anthropic_messages.rs:56-130` (`serve`, `read_request`, here
//! looping over every request) and `crates/frank-ai/tests/user_models.rs:38-58` (`row_toml`).

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread;

const TURNS: usize = 50;
const USER_BYTES: usize = 1024;
const REPLY_BYTES: usize = 65537;

struct Sample {
    turn50_alloc: u64,
    peak_live: u64,
    growth_ok: bool,
    max_rss: u64,
    peak_footprint: u64,
}

struct Work {
    errors: usize,
    replies_ok: usize,
}

fn main() {
    let (before, after, pairs) = parse_args();
    let root = env::temp_dir().join(format!("transcript-bench-{}", std::process::id()));
    let agent_dir = root.join("agent");
    fs::create_dir_all(&agent_dir).expect("create the scratch agent dir");
    let requests = Arc::new(AtomicUsize::new(0));
    let port = serve(requests.clone());
    fs::write(agent_dir.join("models.toml"), row_toml(port)).expect("write models.toml");

    let load_start = load();
    let (smoke_bytes, smoke_exit) = smoke(&after, &agent_dir, &root);
    let requests_before = requests.load(Relaxed);

    let mut work = Work {
        errors: 0,
        replies_ok: 0,
    };
    let mut before_samples = Vec::new();
    let mut after_samples = Vec::new();
    for pair in 0..pairs {
        before_samples.push(sample(
            &before, "before", pair, &agent_dir, &root, &mut work,
        ));
        after_samples.push(sample(&after, "after", pair, &agent_dir, &root, &mut work));
    }
    let load_end = load();
    let requests_made = requests.load(Relaxed) - requests_before;

    println!("load   start {load_start} | end {load_end}");
    report("before", &before_samples);
    report("after", &after_samples);
    println!(
        "alloc  growth_below_one_reply before={} after={}",
        yes_no(before_samples.iter().all(|s| s.growth_ok)),
        yes_no(after_samples.iter().all(|s| s.growth_ok))
    );
    let before_rss: Vec<u64> = before_samples.iter().map(|s| s.max_rss).collect();
    let after_rss: Vec<u64> = after_samples.iter().map(|s| s.max_rss).collect();
    let verdict = if max(&after_rss) < min(&before_rss) {
        "lower"
    } else if min(&after_rss) > max(&before_rss) {
        "higher"
    } else {
        "no measurable difference"
    };
    println!("rss    verdict {verdict}");
    println!(
        "work   errors={} requests={requests_made} replies_ok={}",
        work.errors, work.replies_ok
    );
    println!("smoke  stdout_bytes={smoke_bytes} exit={smoke_exit}");
    let _ = fs::remove_dir_all(&root);
}

fn parse_args() -> (PathBuf, PathBuf, usize) {
    let mut before = None;
    let mut after = None;
    let mut pairs = None;
    let mut args = env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--before" => before = Some(fs::canonicalize(&value).expect("--before dir exists")),
            "--after" => after = Some(fs::canonicalize(&value).expect("--after dir exists")),
            "--pairs" => pairs = Some(value.parse().expect("--pairs is a number")),
            _ => panic!("unknown flag {flag}"),
        }
    }
    (
        before.expect("--before <dir>"),
        after.expect("--after <dir>"),
        pairs.expect("--pairs <n>"),
    )
}

fn row_toml(port: u16) -> String {
    format!(
        r#"
[[models]]
id = "mock"
name = "mock"
api = "openai-completions"
provider = "mock"
baseUrl = "http://127.0.0.1:{port}/v1"
reasoning = false
input = ["text"]
contextWindow = 1000000
maxTokens = 100000
credentialCommand = ["printf", "test-key"]

[models.cost]
input = 0.0
output = 0.0
cacheRead = 0.0
cacheWrite = 0.0
"#
    )
}

fn serve(requests: Arc<AtomicUsize>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let port = listener.local_addr().expect("mock server address").port();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.expect("accept client");
            let requests = requests.clone();
            thread::spawn(move || {
                read_request(&mut socket);
                requests.fetch_add(1, Relaxed);
                let _ = write_reply(&mut socket);
            });
        }
    });
    port
}

fn write_reply(socket: &mut TcpStream) -> std::io::Result<()> {
    let mut body = String::new();
    let piece = "x".repeat(4096);
    for _ in 0..16 {
        body.push_str(&format!(
            "data: {{\"id\":\"mock\",\"model\":\"mock\",\"choices\":[{{\"delta\":{{\"content\":\"{piece}\"}},\"finish_reason\":null}}]}}\n\n"
        ));
    }
    body.push_str(
        "data: {\"id\":\"mock\",\"model\":\"mock\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    );
    body.push_str("data: [DONE]\n\n");
    socket.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
    )?;
    socket.write_all(body.as_bytes())
}

fn read_request(socket: &mut TcpStream) -> usize {
    let mut raw = Vec::new();
    let head_end = loop {
        if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        read_more(socket, &mut raw);
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| {
            value.trim().parse().expect("content-length is a number")
        });
    while raw.len() < head_end + length {
        read_more(socket, &mut raw);
    }
    length
}

fn read_more(socket: &mut TcpStream, raw: &mut Vec<u8>) {
    let mut chunk = [0u8; 4096];
    let n = socket.read(&mut chunk).expect("read request bytes");
    assert!(n > 0, "client closed before the request was complete");
    raw.extend_from_slice(&chunk[..n]);
}

fn load() -> String {
    let out = Command::new("uptime").output().expect("run uptime");
    let text = String::from_utf8_lossy(&out.stdout);
    text.split("load averages:")
        .nth(1)
        .unwrap_or(&text)
        .trim()
        .to_owned()
}

fn frank(dir: &Path, agent_dir: &Path, cwd: &Path) -> Command {
    let mut command = Command::new("/usr/bin/time");
    command
        .arg("-l")
        .arg(dir.join("frank"))
        .current_dir(cwd)
        .env("FRANK_CODING_AGENT_DIR", agent_dir);
    command
}

fn smoke(after: &Path, agent_dir: &Path, root: &Path) -> (usize, i32) {
    let out = frank(after, agent_dir, root)
        .args([
            "-p",
            "hi",
            "--model",
            "mock",
            "--no-approve",
            "--no-session",
        ])
        .output()
        .expect("run the smoke prompt");
    (out.stdout.len(), out.status.code().unwrap_or(-1))
}

fn sample(
    dir: &Path,
    side: &str,
    pair: usize,
    agent_dir: &Path,
    root: &Path,
    work: &mut Work,
) -> Sample {
    let alloc = Command::new(dir.join("examples/transcript_alloc"))
        .output()
        .expect("run transcript_alloc");
    let text = String::from_utf8_lossy(&alloc.stdout);
    let field = |prefix: &str| -> String {
        text.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("transcript_alloc printed no `{prefix}` line"))
            .trim()
            .to_owned()
    };
    let turn50_alloc = field("turn 50 alloc_bytes ").parse().expect("alloc bytes");
    let peak_live = field("peak_live_bytes ").parse().expect("peak live bytes");
    let growth_ok = field("growth_below_one_reply ") == "yes";

    let sessions = root.join(format!("sessions-{side}-{pair}"));
    fs::create_dir_all(&sessions).expect("create the session dir");
    let prompt = "u".repeat(USER_BYTES);
    let mut max_rss = 0;
    let mut peak_footprint = 0;
    for turn in 1..=TURNS {
        let mut command = frank(dir, agent_dir, root);
        command
            .arg("-p")
            .arg(format!("turn {turn} {prompt}"))
            .args(["--model", "mock", "--no-approve", "--session-dir"])
            .arg(&sessions);
        if turn > 1 {
            command.arg("-c");
        }
        let out = command.output().expect("run frank");
        if !out.status.success() {
            work.errors += 1;
        }
        if out.stdout.len() == REPLY_BYTES {
            work.replies_ok += 1;
        }
        if turn == TURNS {
            let stderr = String::from_utf8_lossy(&out.stderr);
            max_rss = time_field(&stderr, "maximum resident set size");
            peak_footprint = time_field(&stderr, "peak memory footprint");
        }
    }
    Sample {
        turn50_alloc,
        peak_live,
        growth_ok,
        max_rss,
        peak_footprint,
    }
}

fn time_field(stderr: &str, name: &str) -> u64 {
    stderr
        .lines()
        .find(|line| line.contains(name))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("/usr/bin/time printed no `{name}` line:\n{stderr}"))
}

fn report(side: &str, samples: &[Sample]) {
    let columns: [(&str, Vec<u64>); 4] = [
        (
            "turn50_alloc_bytes",
            samples.iter().map(|s| s.turn50_alloc).collect(),
        ),
        (
            "peak_live_bytes",
            samples.iter().map(|s| s.peak_live).collect(),
        ),
        (
            "turn50_max_rss",
            samples.iter().map(|s| s.max_rss).collect(),
        ),
        (
            "turn50_peak_footprint",
            samples.iter().map(|s| s.peak_footprint).collect(),
        ),
    ];
    for (name, values) in columns {
        println!(
            "{side:<6} {name} median={} range={}..{}",
            median(&values),
            min(&values),
            max(&values)
        );
    }
}

fn median(values: &[u64]) -> u64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

fn min(values: &[u64]) -> u64 {
    *values.iter().min().expect("at least one pair")
}

fn max(values: &[u64]) -> u64 {
    *values.iter().max().expect("at least one pair")
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}
