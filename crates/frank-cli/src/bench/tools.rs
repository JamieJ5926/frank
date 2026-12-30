//! Bench slice: tools and subagents.
//!
//! Tools: no headless tool-call entry exists on the binary (the only path is a model turn, which
//! spends tokens), so each tool is called in-process through `Setup::definitions`, the same builder
//! and the same `AgentTool::execute` the agent loop uses, against a fixture tree under the scratch
//! dir. Every tool row carries a raw-OS floor measured beside it, and its limiter is picked from
//! the tool-to-floor ratio.
//!
//! Subagents and recorded rows: read from a scratch copy of the real metrics index, so the real one
//! is never opened for write.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use frank_runtime::runtime::setup::Setup;
use frank_settings::lsp::LspSettings;
use frank_settings::web::WebfetchSettings;
use frank_tool_api::api::{ToolDefinition, ToolHost};
use frank_types::JsonObject;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{Ctx, Part, Row, Unit, ms};

const DIRS: usize = 20;
const FILES_PER_DIR: usize = 10;
const LINES_PER_FILE: usize = 100;
const BIG_FILE_LINES: usize = 2000;
const WRITE_BYTES: usize = 4096;
const RECORDED_WINDOW_DAYS: i64 = 30;
const LSP_REQUEST_TIMEOUT_MS: u64 = 8000;
const LSP_STARTUP_WAIT_MS: u64 = 3000;
const SPAN_PART: Part = Part::Subagents;

pub fn measure(ctx: &Ctx) -> Vec<Row> {
    let mut rows = tool_rows(ctx);
    rows.extend(lane_rows(ctx));
    rows.extend(recorded_rows(ctx));
    rows
}

const TOOL_LABELS: [(&str, &str); 8] = [
    ("read", "read (2000-line file)"),
    ("grep", "grep (200 files)"),
    ("find", "find (200 files)"),
    ("edit", "edit (one replace)"),
    ("write", "write (4 KB)"),
    ("bash", "bash (echo)"),
    ("webfetch", "web: webfetch (loopback 30 KB html)"),
    ("lsp", "lsp symbols (warm)"),
];

fn skipped_tools(why: &str) -> Vec<Row> {
    TOOL_LABELS
        .iter()
        .map(|(_, label)| Row::skipped(Part::Tools, *label, why))
        .collect()
}

fn tool_rows(ctx: &Ctx) -> Vec<Row> {
    let workspace = ctx.scratch.join("tools-ws");
    let agent = ctx.scratch.join("tools-agent");
    let fixture = write_fixture(&workspace)
        .and_then(|()| std::fs::create_dir_all(agent.join("scratch")))
        .map_err(|error| format!("fixture under scratch: {error}"));
    if let Err(why) = fixture {
        return skipped_tools(&why);
    }
    let setup = match Setup::load_in(workspace.clone(), Some(false)) {
        Ok(mut setup) => {
            setup.agent_dir = agent;
            setup
                .loaded
                .settings
                .get_mut::<WebfetchSettings>()
                .allow_private_hosts = true;
            let lsp = setup.loaded.settings.get_mut::<LspSettings>();
            lsp.request_timeout_ms = LSP_REQUEST_TIMEOUT_MS;
            lsp.startup_wait_ms = LSP_STARTUP_WAIT_MS;
            setup
        }
        Err(error) => return skipped_tools(&format!("Setup::load_in: {error:#}")),
    };
    let names = [
        frank_tools::read::NAME,
        frank_tools::grep::NAME,
        frank_tools::find::NAME,
        frank_tools::edit::NAME,
        frank_tools::write::NAME,
        frank_tools::bash::NAME,
        frank_tools_web::webfetch::NAME,
        frank_lsp::tool::NAME,
    ];
    let auth_dir = frank_archive::accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    match frank_archive::accounts::load(&setup.agent_dir, auth_dir) {
        Ok(loaded) => frank_runtime::runtime::setup::print_warnings(&loaded.warnings),
        Err(error) => return skipped_tools(&format!("accounts: {error:#}")),
    };
    let (definitions, _jobs) = match setup.definitions(
        &names,
        &ToolHost::default(),
        None,
        0,
        None,
        None,
        &frank_tools_lanes::tools::yield_tool::LastAssistantText::new(),
        None,
        Vec::new(),
        &[],
        "bench",
        None,
        Default::default(),
        None,
        None,
        frank_runtime::runtime::setup::load_rules(
            &setup.agent_dir,
            setup.project_config().as_deref(),
            &mut Vec::new(),
        )
        .into(),
    ) {
        Ok(built) => built,
        Err(error) => return skipped_tools(&format!("Setup::definitions: {error:#}")),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return skipped_tools(&format!("tokio runtime: {error}")),
    };
    let harness = Harness {
        runtime,
        cancel: CancellationToken::new(),
    };
    let server = match PageServer::start(html_page()) {
        Ok(server) => server,
        Err(error) => return skipped_tools(&format!("loopback page server: {error}")),
    };
    let find_def = |name: &str| {
        definitions
            .iter()
            .find(|definition| definition.tool.definition().name == name)
    };
    let abs = |relative: &str| workspace.join(relative).to_string_lossy().into_owned();
    let tree = workspace.join("src");
    let big = workspace.join("big.txt");
    let edit_file = workspace.join("edit.txt");
    let write_file = workspace.join("out.txt");
    let write_body = "w".repeat(WRITE_BYTES);
    let url = format!("http://{}/", server.addr);

    let read_floor = || std::fs::read_to_string(&big).map(drop);
    let tree_read_floor = || read_tree(&tree, true).map(drop);
    let tree_walk_floor = || read_tree(&tree, false).map(drop);
    let edit_floor = || {
        let text = std::fs::read_to_string(&edit_file)?;
        std::fs::write(&edit_file, text)
    };
    let write_floor = || std::fs::write(&write_file, &write_body);
    let shell_floor = || {
        let status = Command::new("/bin/sh")
            .args(["-c", "echo bench"])
            .stdout(Stdio::null())
            .status()?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| std::io::Error::other("sh exited nonzero"))
    };
    let http_floor = || raw_get(server.addr);

    let specs = [
        Spec {
            name: "read",
            calls: vec![args(json!({"path": abs("big.txt")}))],
            floor: &read_floor,
            bound: "disk read (page cache)",
            overhead: "line numbering and truncation in the tool",
        },
        Spec {
            name: "grep",
            calls: vec![args(
                json!({"pattern": "needle_[0-9]+", "path": abs("src")}),
            )],
            floor: &tree_read_floor,
            bound: "disk read of every file (page cache)",
            overhead: "regex scan and result formatting in the tool",
        },
        Spec {
            name: "find",
            calls: vec![args(json!({"pattern": "**/f7.rs", "path": abs("src")}))],
            floor: &tree_walk_floor,
            bound: "directory walk (filesystem metadata)",
            overhead: "glob matching, ignore rules and sorting in the tool",
        },
        Spec {
            name: "edit",
            calls: vec![
                args(json!({
                    "path": abs("edit.txt"),
                    "edits": [{"oldText": "alpha_marker", "newText": "beta_marker"}],
                })),
                args(json!({
                    "path": abs("edit.txt"),
                    "edits": [{"oldText": "beta_marker", "newText": "alpha_marker"}],
                })),
            ],
            floor: &edit_floor,
            bound: "file read + write",
            overhead: "diff, anchor and mutation-queue work in the tool",
        },
        Spec {
            name: "write",
            calls: vec![args(
                json!({"path": abs("out.txt"), "content": write_body.clone()}),
            )],
            floor: &write_floor,
            bound: "file write",
            overhead: "mutation queue and path checks in the tool",
        },
        Spec {
            name: "bash",
            calls: vec![args(json!({"command": "echo bench"}))],
            floor: &shell_floor,
            bound: "process spawn (sh -c)",
            overhead: "shell setup, sandbox and output capture in the tool",
        },
        Spec {
            name: "webfetch",
            calls: vec![args(json!({"url": url}))],
            floor: &http_floor,
            bound: "loopback TCP round trip",
            overhead: "HTTP client, html-to-text conversion in the tool",
        },
    ];
    let mut rows: Vec<Vec<Row>> = specs
        .iter()
        .map(|spec| tool_row(&harness, find_def(spec.name), spec, ctx.runs))
        .collect();
    rows.push(lsp_rows(&harness, find_def("lsp"), ctx.runs));
    rows.into_iter().flatten().collect()
}

struct Harness {
    runtime: tokio::runtime::Runtime,
    cancel: CancellationToken,
}

impl Harness {
    fn call(&self, definition: &ToolDefinition, arguments: &JsonObject) -> Result<f64, String> {
        let start = Instant::now();
        let outcome = self.runtime.block_on(definition.tool.execute(
            "bench",
            arguments,
            &self.cancel,
            &|_| {},
        ));
        let elapsed = ms(start.elapsed());
        match outcome {
            Ok(result) if !result.is_error => Ok(elapsed),
            Ok(result) => Err(cut(&format!("{:?}", result.content))),
            Err(error) => Err(cut(&format!("{error:#}"))),
        }
    }
}

struct Spec<'a> {
    name: &'static str,
    calls: Vec<JsonObject>,
    floor: &'a dyn Fn() -> std::io::Result<()>,
    bound: &'static str,
    overhead: &'static str,
}

fn label_of(name: &str) -> &'static str {
    TOOL_LABELS
        .iter()
        .find(|(tool, _)| *tool == name)
        .map_or("tool", |(_, label)| label)
}

fn tool_row(
    harness: &Harness,
    definition: Option<&ToolDefinition>,
    spec: &Spec<'_>,
    runs: usize,
) -> Vec<Row> {
    let label = label_of(spec.name);
    let skip = |why: String| vec![Row::skipped(Part::Tools, label, why)];
    let Some(definition) = definition else {
        return skip(format!(
            "{} is not in this build's active tool set",
            spec.name
        ));
    };
    let mut call_index = 0;
    let mut next = || {
        let call = &spec.calls[call_index % spec.calls.len()];
        call_index += 1;
        call
    };
    if let Err(why) = harness.call(definition, next()) {
        return skip(format!("{} call failed: {why}", spec.name));
    }
    let mut tool = Vec::with_capacity(runs);
    for _ in 0..runs {
        match harness.call(definition, next()) {
            Ok(elapsed) => tool.push(elapsed),
            Err(why) => return skip(format!("{} call failed: {why}", spec.name)),
        }
    }
    let mut floor = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        if let Err(error) = (spec.floor)() {
            return skip(format!("{} floor failed: {error}", spec.name));
        }
        floor.push(ms(start.elapsed()));
    }
    let limiter = ratio_limiter(spec.bound, spec.overhead, &tool, &floor);
    vec![Row::from_samples(
        Part::Tools,
        label,
        Unit::Ms,
        tool,
        limiter,
    )]
}

fn lsp_rows(harness: &Harness, definition: Option<&ToolDefinition>, runs: usize) -> Vec<Row> {
    let warm_label = label_of("lsp");
    let cold_label = "lsp symbols (cold, server start)";
    let skip = |why: String| {
        vec![
            Row::skipped(Part::Tools, cold_label, why.clone()),
            Row::skipped(Part::Tools, warm_label, why),
        ]
    };
    let Some(definition) = definition else {
        return skip("lsp is not in this build's active tool set".to_owned());
    };
    let call = args(json!({"action": "symbols", "file": "lsp/lib.rs"}));
    let cold = match harness.call(definition, &call) {
        Ok(elapsed) => elapsed,
        Err(why) => return skip(format!("lsp symbols call failed: {why}")),
    };
    let mut warm = Vec::with_capacity(runs);
    for _ in 0..runs {
        match harness.call(definition, &call) {
            Ok(elapsed) => warm.push(elapsed),
            Err(why) => {
                return vec![
                    Row::from_samples(
                        Part::Tools,
                        cold_label,
                        Unit::Ms,
                        vec![cold],
                        "language-server process spawn + initialize (the first call starts it)",
                    ),
                    Row::skipped(Part::Tools, warm_label, format!("warm call failed: {why}")),
                ];
            }
        }
    }
    let warm_median = median(&warm);
    vec![
        Row::from_samples(
            Part::Tools,
            cold_label,
            Unit::Ms,
            vec![cold],
            format!(
                "language-server process spawn + initialize: {cold:.0} ms cold against {warm_median:.1} ms warm for the same request"
            ),
        ),
        Row::from_samples(
            Part::Tools,
            warm_label,
            Unit::Ms,
            warm,
            format!(
                "language-server stdio round trip for *.rs; the server is already up (cold start cost {cold:.0} ms)"
            ),
        ),
    ]
}

fn ratio_limiter(bound: &str, overhead: &str, tool: &[f64], floor: &[f64]) -> String {
    let (tool, floor) = (median(tool), median(floor));
    if tool <= floor * 2.0 + 0.5 {
        format!("{bound}: raw floor {floor:.2} ms of the tool's {tool:.2} ms")
    } else {
        format!(
            "{overhead}: the raw {bound} floor is only {floor:.2} ms of the tool's {tool:.2} ms"
        )
    }
}

fn median(samples: &[f64]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    match sorted.len() {
        0 => 0.0,
        n if n % 2 == 1 => sorted[n / 2],
        n => f64::midpoint(sorted[n / 2 - 1], sorted[n / 2]),
    }
}

fn cut(text: &str) -> String {
    let flat = text.replace('\n', " ");
    match flat.char_indices().nth(160) {
        Some((end, _)) => format!("{}…", &flat[..end]),
        None => flat,
    }
}

fn args(value: serde_json::Value) -> JsonObject {
    match value {
        serde_json::Value::Object(map) => map,
        _ => JsonObject::new(),
    }
}

fn write_fixture(workspace: &Path) -> std::io::Result<()> {
    write_tree(&workspace.join("src"))?;
    let mut big = String::new();
    for line in 0..BIG_FILE_LINES {
        big.push_str(&format!(
            "line {line}: the quick brown fox jumps over the lazy dog\n"
        ));
    }
    std::fs::write(workspace.join("big.txt"), big)?;
    std::fs::write(workspace.join("edit.txt"), "header\nalpha_marker\nfooter\n")?;
    std::fs::create_dir_all(workspace.join("lsp"))?;
    std::fs::write(
        workspace.join("lsp").join("lib.rs"),
        "pub struct Counter {\n    pub total: u64,\n}\n\nimpl Counter {\n    pub fn bump(&mut self, by: u64) {\n        self.total += by;\n    }\n}\n\npub fn make() -> Counter {\n    Counter { total: 0 }\n}\n",
    )
}

fn write_tree(root: &Path) -> std::io::Result<()> {
    for dir in 0..DIRS {
        let path = root.join(format!("d{dir}"));
        std::fs::create_dir_all(&path)?;
        for file in 0..FILES_PER_DIR {
            let mut text = String::new();
            for line in 0..LINES_PER_FILE {
                if file == 0 && line == 50 {
                    text.push_str(&format!("// needle_{dir}\n"));
                } else {
                    text.push_str(&format!(
                        "fn item_{dir}_{file}_{line}() -> u32 {{ {line} }}\n"
                    ));
                }
            }
            std::fs::write(path.join(format!("f{file}.rs")), text)?;
        }
    }
    Ok(())
}

fn read_tree(dir: &Path, contents: bool) -> std::io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            count += read_tree(&entry.path(), contents)?;
        } else {
            if contents {
                std::fs::read(entry.path())?;
            }
            count += 1;
        }
    }
    Ok(count)
}

fn html_page() -> String {
    let mut page = String::from("<html><head><title>bench</title></head><body>");
    for paragraph in 0..300 {
        page.push_str(&format!(
            "<p>paragraph {paragraph}: <b>lorem</b> ipsum dolor sit amet, consectetur adipiscing elit.</p>"
        ));
    }
    page.push_str("</body></html>");
    page
}

fn raw_get(addr: SocketAddr) -> std::io::Result<()> {
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: bench\r\nConnection: close\r\n\r\n")?;
    let mut sink = Vec::new();
    stream.read_to_end(&mut sink).map(drop)
}

struct PageServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PageServer {
    fn start(body: String) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            for stream in listener.incoming() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 4096];
                let mut seen = 0;
                while seen < request.len() {
                    match stream.read(&mut request[seen..]) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            seen += read;
                            if request[..seen]
                                .windows(4)
                                .any(|window| window == b"\r\n\r\n")
                            {
                                break;
                            }
                        }
                    }
                }
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });
        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for PageServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const LANE_SETUP: &str = "lane setup + teardown (frank task, no command)";
const LANE_RUN: &str = "lane setup + run `true` + diff + teardown (frank task)";

fn skipped_lanes(why: &str) -> Vec<Row> {
    [LANE_SETUP, LANE_RUN]
        .iter()
        .map(|name| Row::skipped(Part::Subagents, *name, why))
        .collect()
}

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .args(["-c", "user.name=bench", "-c", "user.email=bench@localhost"])
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|error| format!("git {args:?}: {error}"))?;
    output.status.success().then_some(()).ok_or_else(|| {
        format!(
            "git {args:?}: {}",
            cut(&String::from_utf8_lossy(&output.stderr))
        )
    })
}

fn lane_rows(ctx: &Ctx) -> Vec<Row> {
    let source = ctx.scratch.join("lane-src");
    let prepared = write_tree(&source.join("src"))
        .map_err(|error| format!("lane source: {error}"))
        .and_then(|()| git(&source, &["init", "-q"]))
        .and_then(|()| git(&source, &["add", "-A"]))
        .and_then(|()| git(&source, &["commit", "-q", "-m", "bench"]));
    if let Err(why) = prepared {
        return skipped_lanes(&why);
    }
    let startup = match ctx.sample_frank(&["--version"]) {
        Ok(samples) => samples,
        Err(error) => return skipped_lanes(&format!("frank --version floor: {error:#}")),
    };
    let mut floors = Vec::with_capacity(ctx.runs);
    for sample in 0..ctx.runs {
        match copy_remove_floor(ctx, &source, sample) {
            Ok(elapsed) => floors.push(elapsed),
            Err(why) => return skipped_lanes(&why),
        }
    }
    let floor_total = median(&startup) + median(&floors);
    let mut rows = Vec::with_capacity(2);
    let mut setup_median = 0.0;
    for (name, extra) in [
        (LANE_SETUP, &[][..]),
        (LANE_RUN, &["--command", "true"][..]),
    ] {
        let mut samples = Vec::with_capacity(ctx.runs);
        let mut detail = String::new();
        for _ in 0..ctx.runs {
            match run_lane(ctx, &source, extra) {
                Ok((elapsed, stdout)) => {
                    samples.push(elapsed);
                    if detail.is_empty() {
                        detail = lane_detail(&stdout);
                    }
                }
                Err(why) => {
                    rows.push(Row::skipped(Part::Subagents, name, why));
                    samples.clear();
                    break;
                }
            }
        }
        if samples.is_empty() {
            continue;
        }
        let tool = median(&samples);
        let limiter = if extra.is_empty() {
            setup_median = tool;
            if tool <= floor_total * 2.0 + 5.0 {
                format!(
                    "process start + {detail} clone/teardown: raw floor (frank --version {:.0} ms + cp -R/rm -rf {:.0} ms) is {floor_total:.0} ms of {tool:.0} ms",
                    median(&startup),
                    median(&floors),
                )
            } else {
                format!(
                    "lane bookkeeping beyond the {detail} clone: raw floor (frank --version {:.0} ms + cp -R/rm -rf {:.0} ms) is only {floor_total:.0} ms of {tool:.0} ms",
                    median(&startup),
                    median(&floors),
                )
            }
        } else {
            format!(
                "running the command and capturing the diff adds {:.0} ms over setup-only ({setup_median:.0} ms, {detail})",
                tool - setup_median,
            )
        };
        rows.push(Row::from_samples(
            Part::Subagents,
            name,
            Unit::Ms,
            samples,
            limiter,
        ));
    }
    rows
}

fn run_lane(ctx: &Ctx, source: &Path, extra: &[&str]) -> Result<(f64, String), String> {
    let start = Instant::now();
    let output = Command::new(&ctx.binary)
        .args(["task", "--isolation", "auto"])
        .args(extra)
        .current_dir(source)
        .env("FRANK_CODING_AGENT_DIR", &ctx.scratch)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .output()
        .map_err(|error| format!("frank task: {error}"))?;
    let elapsed = ms(start.elapsed());
    if !output.status.success() {
        return Err(format!(
            "frank task exited {}: {}",
            output.status,
            cut(&String::from_utf8_lossy(&output.stderr))
        ));
    }
    Ok((
        elapsed,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    ))
}

fn lane_detail(stdout: &str) -> String {
    let field = |key: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
    };
    format!(
        "{} backend, {} files",
        field("isolation:").unwrap_or("unknown"),
        field("seeded:").unwrap_or("?")
    )
}

fn copy_remove_floor(ctx: &Ctx, source: &Path, sample: usize) -> Result<f64, String> {
    let destination = ctx.scratch.join(format!("lane-floor-{sample}"));
    let mut copy = Command::new("cp");
    copy.arg(if cfg!(target_os = "macos") {
        "-cR"
    } else {
        "-R"
    });
    copy.arg(source).arg(&destination);
    let mut remove = Command::new("rm");
    remove.arg("-rf").arg(&destination);
    let quiet = |command: &mut Command| {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    };
    quiet(&mut copy);
    quiet(&mut remove);
    let copied = super::time_status(&mut copy).map_err(|error| format!("cp floor: {error:#}"))?;
    let removed =
        super::time_status(&mut remove).map_err(|error| format!("rm floor: {error:#}"))?;
    Ok(ms(copied) + ms(removed))
}

fn recorded_skips(why: &str) -> Vec<Row> {
    vec![
        Row::skipped(Part::ModelCalls, "turn p50 (recorded model call wall)", why),
        Row::skipped(Part::Tools, "recorded tool_call p50 per name", why),
        Row::skipped(SPAN_PART, "task spawn to first child token (recorded)", why),
        Row::skipped(SPAN_PART, "child settle to parent wake (recorded)", why),
        Row::skipped(
            SPAN_PART,
            "task spawn to last child call done (recorded)",
            why,
        ),
    ]
}

fn recorded_rows(ctx: &Ctx) -> Vec<Row> {
    let setup = match Setup::load(Some(false)) {
        Ok(setup) => setup,
        Err(error) => return recorded_skips(&format!("Setup::load: {error:#}")),
    };
    let copy = ctx.scratch.join("metrics-copy.sqlite");
    let source = match setup.index_location().path() {
        Ok(path) => path,
        Err(error) => return recorded_skips(&format!("index path: {error:#}")),
    };
    if !source.is_file() {
        return recorded_skips(&format!("no metrics index at {}", source.display()));
    }
    let mut wal = source.clone().into_os_string();
    wal.push("-wal");
    let wal = std::path::PathBuf::from(wal);
    let mut copy_wal = copy.clone().into_os_string();
    copy_wal.push("-wal");
    let copied = std::fs::copy(&source, &copy).and_then(|_| {
        if wal.is_file() {
            std::fs::copy(&wal, &copy_wal).map(drop)
        } else {
            Ok(())
        }
    });
    if let Err(error) = copied {
        return recorded_skips(&format!("copying the metrics index: {error}"));
    }
    let location = frank_archive::index::Location {
        agent_dir: ctx.scratch.clone(),
        metrics_db: Some(std::path::PathBuf::from("metrics-copy.sqlite")),
        legacy_search_db: None,
        busy_timeout_ms: setup
            .loaded
            .settings
            .get::<frank_settings::metrics::MetricsSettings>()
            .busy_timeout_ms,
    };
    let store = match location.open() {
        Ok(store) => store,
        Err(error) => return recorded_skips(&format!("opening the index copy: {error:#}")),
    };
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    if let Ok(root) = setup.sessions_root(None) {
        let parts = frank_archive::index::Parts {
            metrics: true,
            search_live_secs: None,
            error_text_max_bytes: setup
                .loaded
                .settings
                .get::<frank_settings::metrics::MetricsSettings>()
                .error_text_max_bytes,
        };
        let _ = frank_archive::index::catch_up(
            &store.conn,
            &root,
            parts,
            now_ms,
            frank_archive::index::UNBOUNDED,
        );
    }
    let since = now_ms - RECORDED_WINDOW_DAYS * 86_400_000;
    let mut rows = Vec::new();
    for part in [
        turn_rows(&store, since),
        tool_call_rows(&store, since),
        span_rows(&store, since),
    ] {
        match part {
            Ok(mut part) => rows.append(&mut part),
            Err(error) => rows.extend(recorded_skips(&format!("index query: {error:#}"))),
        }
    }
    rows
}

fn turn_rows(store: &frank_archive::index::Store, since: i64) -> anyhow::Result<Vec<Row>> {
    let mut statement = store.conn.prepare(
        "SELECT wall_ms FROM call WHERE purpose = 'turn' AND wall_ms IS NOT NULL AND ts_ms >= ?1",
    )?;
    let samples = statement
        .query_map([since], |row| row.get::<_, i64>(0))?
        .map(|value| value.map(|value| value as f64))
        .collect::<Result<Vec<f64>, _>>()?;
    let name = "turn p50 (recorded model call wall)";
    Ok(vec![
        if samples.is_empty() {
            Row::skipped(
                Part::ModelCalls,
                name,
                format!("no turn call with timing in the last {RECORDED_WINDOW_DAYS} days"),
            )
        } else {
            let limiter = format!(
                "model provider latency: request start to done of each turn call over {RECORDED_WINDOW_DAYS} days of the journal, not re-run"
            );
            Row::from_samples(Part::ModelCalls, name, Unit::Ms, samples, limiter)
        },
        Row::skipped(
            Part::ModelCalls,
            "full turn wall incl. tools (recorded)",
            "the index records only each model call's request_start/first_token/done and each tool_call's started/duration; no turn start or end timestamp is recorded, so a turn's own wall cannot be derived",
        ),
    ])
}

/// One recorded `tool_call` row: timed, refused by Frank, or both.
struct RecordedCall {
    name: String,
    duration_ms: Option<i64>,
    is_error: bool,
    refused: bool,
}

fn tool_call_rows(store: &frank_archive::index::Store, since: i64) -> anyhow::Result<Vec<Row>> {
    let mut statement = store.conn.prepare(
        "SELECT name, duration_ms, is_error, refused FROM tool_call \
         WHERE started_ms >= ?1 AND (duration_ms IS NOT NULL OR refused = 1) ORDER BY name",
    )?;
    let calls = statement
        .query_map([since], |row| {
            Ok(RecordedCall {
                name: row.get(0)?,
                duration_ms: row.get(1)?,
                is_error: row.get::<_, Option<i64>>(2)?.is_some_and(|value| value != 0),
                refused: row.get::<_, Option<i64>>(3)? == Some(1),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows = Vec::new();
    let mut at = 0;
    while at < calls.len() {
        let name = &calls[at].name;
        let end = calls[at..]
            .iter()
            .position(|call| call.name != *name)
            .map_or(calls.len(), |len| at + len);
        let group = &calls[at..end];
        at = end;
        let samples: Vec<f64> = group
            .iter()
            .filter_map(|call| call.duration_ms)
            .map(|duration| duration as f64)
            .collect();
        let errors = group
            .iter()
            .filter(|call| call.is_error && !call.refused)
            .count();
        let refused = group.iter().filter(|call| call.refused).count();
        if samples.is_empty() {
            rows.push(Row::skipped(
                Part::Tools,
                format!("{name} p50 (recorded)"),
                format!(
                    "no timed call, {refused} refused by Frank in the last {RECORDED_WINDOW_DAYS} days"
                ),
            ));
            continue;
        }
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        let p90 = sorted[(sorted.len() * 9 / 10).min(sorted.len() - 1)];
        let limiter = format!(
            "{}: p90 {p90:.0} ms against p50 {:.0} ms over {} timed calls; {errors} errors, {refused} refused by Frank (untimed refusals included), last {RECORDED_WINDOW_DAYS} days of the journal, not re-run",
            recorded_bound(name),
            median(&samples),
            samples.len(),
        );
        rows.push(Row::from_samples(
            Part::Tools,
            format!("{name} p50 (recorded)"),
            Unit::Ms,
            samples,
            limiter,
        ));
    }
    if rows.is_empty() {
        rows.push(Row::skipped(
            Part::Tools,
            "recorded tool_call p50 per name",
            format!("no timed tool_call in the last {RECORDED_WINDOW_DAYS} days"),
        ));
    }
    Ok(rows)
}

fn recorded_bound(name: &str) -> &'static str {
    match name {
        "bash" | "eval" => "the command or code each call ran (process + its own work)",
        "read" | "grep" | "find" | "ls" | "edit" | "write" => {
            "disk and in-process tool work for each call's arguments"
        }
        "webfetch" | "web_search" => "network round trip to the remote host",
        "jobs" | "wait" => "waiting on a background job's own runtime",
        "task" => "child spawn (async spawns return in milliseconds) or wait for the child",
        _ => "the tool's own work",
    }
}

fn span_rows(store: &frank_archive::index::Store, since: i64) -> anyhow::Result<Vec<Row>> {
    let mut statement = store.conn.prepare(
        "SELECT t.started_ms, t.duration_ms, \
           (SELECT MIN(c.first_token_ms) FROM call c WHERE c.session_id = t.session_id \
              AND c.lane = t.child_session_id AND c.first_token_ms >= t.started_ms), \
           (SELECT MAX(c.done_ms) FROM call c WHERE c.session_id = t.session_id \
              AND c.lane = t.child_session_id AND c.done_ms >= t.started_ms), \
           (SELECT MAX(c.done_ms) FROM call c WHERE c.session_id = t.session_id \
              AND c.lane = t.child_session_id AND c.done_ms >= t.started_ms \
              AND c.done_ms <= t.started_ms + t.duration_ms) \
         FROM tool_call t WHERE t.child_session_id IS NOT NULL AND t.started_ms IS NOT NULL \
           AND t.started_ms >= ?1",
    )?;
    let tasks = statement
        .query_map([since], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let first_token: Vec<f64> = tasks
        .iter()
        .filter_map(|(started, _, first, _, _)| first.map(|first| (first - started) as f64))
        .collect();
    let to_wake: Vec<f64> = tasks
        .iter()
        .filter_map(|(started, duration, _, _, done_in_wait)| {
            let (duration, done) = ((*duration)?, (*done_in_wait)?);
            let lag = started + duration - done;
            (lag >= 0).then_some(lag as f64)
        })
        .collect();
    let to_done: Vec<f64> = tasks
        .iter()
        .filter_map(|(started, _, _, done, _)| done.map(|done| (done - started) as f64))
        .collect();
    let (spawns, with_calls) = (tasks.len(), first_token.len());
    let mut rows = vec![
        span_row(
            "task spawn to first child token (recorded)",
            first_token,
            format!(
                "model provider time to first token plus spawn and prompt build: first child call at or after the task call, {with_calls} of {spawns} spawned children have call rows"
            ),
            format!("no task spawn with a child call row in the last {RECORDED_WINDOW_DAYS} days ({spawns} spawns)"),
        ),
        span_row(
            "child settle to parent wake (recorded)",
            to_wake,
            "child's last model call done to the waiting task call returning: includes the child's final tool run and yield handling, so an upper bound on wake alone; only task calls that waited (duration spans a child call)".to_owned(),
            format!("no task call that waited on its child in the last {RECORDED_WINDOW_DAYS} days ({spawns} spawns)"),
        ),
        span_row(
            "task spawn to last child call done (recorded)",
            to_done,
            "the child's own work (model calls and tools) after the spawn; lower bound of spawn to settle because the settle event itself is not recorded".to_owned(),
            format!("no task spawn with a child call row in the last {RECORDED_WINDOW_DAYS} days ({spawns} spawns)"),
        ),
    ];
    let mut orphans = store.conn.prepare(
        "SELECT COUNT(DISTINCT lane), COUNT(DISTINCT CASE WHEN lane NOT IN \
           (SELECT child_session_id FROM tool_call WHERE child_session_id IS NOT NULL) THEN lane END) \
         FROM call WHERE lane IS NOT NULL AND ts_ms >= ?1",
    )?;
    let (lanes, without_spawn): (i64, i64) =
        orphans.query_row([since], |row| Ok((row.get(0)?, row.get(1)?)))?;
    if without_spawn > 0 {
        rows.push(Row::skipped(
            SPAN_PART,
            "lane spawn to settle for `frank lane spawn` lanes (recorded)",
            format!(
                "{without_spawn} of {lanes} lanes with calls in the index have no task tool_call row, so no spawn timestamp; the index records no lane spawn or settle event. Spawn and settle times would have to be written as journal entries (or tool_call-like rows) by the daemon lane runner"
            ),
        ));
    }
    Ok(rows)
}

fn span_row(name: &str, samples: Vec<f64>, limiter: String, none: String) -> Row {
    if samples.is_empty() {
        Row::skipped(SPAN_PART, name, none)
    } else {
        Row::from_samples(SPAN_PART, name, Unit::Ms, samples, limiter)
    }
}
