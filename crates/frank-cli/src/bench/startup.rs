//! Bench slice: start-up, prompt and daemon/RPC.
//!
//! Everything runs the real binary against its own agent dir `<scratch>/startup`, a copy of the
//! user's configuration whose `daemon.dir` family and `[machines.*]` roster are dropped, so the copy
//! can never name the shared daemon or open peer tunnels. The daemon this slice starts lives in that
//! dir and is stopped before it returns.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use frank_rpc::client::UnixClient;
use frank_rpc::commands::{self, entries::Op, open::OpenRequest};
use frank_rpc::daemon::{DaemonPaths, LANE_DEPTH_ENV};
use frank_rpc::protocol::{ServerMsg, Target};

use super::{Ctx, Part, Row, Unit, ms, time_status};

const COPIED: &[&str] = &[
    "settings.toml",
    "models.toml",
    "accounts.toml",
    "agents",
    "oauth",
    "skills",
    "roles",
    "profiles",
];
const DROPPED_KEYS: &[&[&str]] = &[
    &["daemon", "dir"],
    &["daemon", "rootsFile"],
    &["daemon", "tokenFile"],
    &["memory", "dir"],
    &["msg", "dir"],
    &["devices", "lockDir"],
    &["build", "storeDir"],
    &["build", "lockDir"],
    &["machines"],
];
const CHAT_FRAME_LIMIT: Duration = Duration::from_secs(10);
const FEED_WAIT: Duration = Duration::from_secs(3);
const FEED_QUIET: Duration = Duration::from_millis(100);
const MAX_SEATS: usize = 6;
const ROUND_TRIPS: usize = 300;

pub(super) struct Home<'a> {
    pub(super) binary: &'a Path,
    pub(super) dir: PathBuf,
}

impl Home<'_> {
    pub(super) fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.binary);
        command
            .args(args)
            .env("FRANK_CODING_AGENT_DIR", &self.dir)
            .env_remove(LANE_DEPTH_ENV)
            .current_dir(&self.dir)
            .stdin(Stdio::null());
        command
    }

    /// Every `daemon start` and `daemon stop` a slice runs goes through here, so a stop signal waits for the
    /// one in flight. The lock is taken before the clock starts.
    pub(super) fn time(&self, args: &[&str]) -> anyhow::Result<f64> {
        let mut command = self.command(args);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let _call = (args.first() == Some(&"daemon")).then(super::daemon_call);
        time_status(&mut command).map(ms)
    }

    /// One untimed run first, so the first sample is not the one that reads the binary from disk.
    fn sample(&self, args: &[&str], runs: usize) -> anyhow::Result<Vec<f64>> {
        self.time(args)?;
        (0..runs).map(|_| self.time(args)).collect()
    }

    fn stdout(&self, args: &[&str]) -> anyhow::Result<String> {
        let out = self
            .command(args)
            .stderr(Stdio::null())
            .output()
            .with_context(|| format!("run frank {}", args.join(" ")))?;
        anyhow::ensure!(
            out.status.success(),
            "frank {} exited with {}",
            args.join(" "),
            out.status
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

pub fn measure(ctx: &Ctx) -> Vec<Row> {
    let mut rows = Vec::new();
    let home = Home {
        binary: &ctx.binary,
        dir: ctx.scratch.join("startup"),
    };
    if let Err(error) = prepare(ctx, &home.dir) {
        let why = format!("could not prepare the scratch agent dir: {error:#}");
        return skipped_all(&why);
    }
    let _ = home.time(&["daemon", "stop"]);
    let version = startup_rows(ctx, &home, &mut rows);
    let prompt_dump = prompt_rows(ctx, &home, version, &mut rows);
    chat_rows(ctx, &home, &mut rows);
    daemon_rows(ctx, &home, version, &mut rows);
    daemon_rpc_rows(ctx, &home, prompt_dump, &mut rows);
    let _ = home.time(&["daemon", "stop"]);
    rows
}

fn skipped_all(why: &str) -> Vec<Row> {
    [
        (Part::Startup, "frank --version"),
        (
            Part::Startup,
            "settings + profile load (frank profile list)",
        ),
        (Part::Startup, "settings load (frank config show)"),
        (Part::Startup, "chat first frame"),
        (Part::Startup, "daemon spawn to ready"),
        (Part::Startup, "daemon handover"),
        (Part::Prompt, "system prompt assembly (frank prompt dump)"),
        (Part::Prompt, "seat roster load (frank seats)"),
        (Part::Prompt, "token count + tool schemas per seat"),
        (Part::DaemonRpc, "request round trip"),
        (Part::DaemonRpc, "attach"),
        (Part::DaemonRpc, "feed fold"),
    ]
    .into_iter()
    .map(|(part, name)| Row::skipped(part, name, why))
    .collect()
}

pub(super) fn prepare(ctx: &Ctx, dir: &Path) -> anyhow::Result<()> {
    super::track_agent_dir(dir);
    fs::create_dir_all(dir)?;
    for name in COPIED {
        let from = ctx.agent_dir.join(name);
        if from.is_dir() {
            copy_dir(&from, &dir.join(name))?;
        } else if from.is_file() {
            fs::copy(&from, dir.join(name))?;
        }
    }
    let settings = dir.join("settings.toml");
    if settings.is_file() {
        let mut table: toml::Table = fs::read_to_string(&settings)?
            .parse()
            .context("parse the copied settings.toml")?;
        for path in DROPPED_KEYS {
            let Some((key, parents)) = path.split_last() else {
                continue;
            };
            let mut node = Some(&mut table);
            for parent in parents {
                node = node
                    .and_then(|t| t.get_mut(*parent))
                    .and_then(toml::Value::as_table_mut);
            }
            if let Some(node) = node {
                node.remove(*key);
            }
        }
        fs::write(&settings, toml::to_string(&table)?)?;
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = fs::metadata(entry.path())?;
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn push_timed(
    rows: &mut Vec<Row>,
    part: Part,
    name: &str,
    samples: anyhow::Result<Vec<f64>>,
    limiter: impl FnOnce(f64) -> String,
) -> Option<f64> {
    match samples {
        Ok(samples) => {
            let mut row = Row::from_samples(part, name, Unit::Ms, samples, String::new());
            row.limiter = limiter(row.value);
            let value = row.value;
            rows.push(row);
            Some(value)
        }
        Err(error) => {
            rows.push(Row::skipped(part, name, format!("{error:#}")));
            None
        }
    }
}

fn above(value: f64, floor: f64) -> String {
    let delta = value - floor;
    if delta.abs() < floor * 0.1 {
        format!("{delta:+.1} ms, within 10% of the {floor:.1} ms floor")
    } else {
        format!("{delta:+.1} ms over the {floor:.1} ms floor")
    }
}

fn spawn_floor(runs: usize) -> Option<f64> {
    let mut samples = Vec::new();
    for _ in 0..=runs {
        let mut command = Command::new("true");
        command.stdout(Stdio::null()).stderr(Stdio::null());
        samples.push(ms(time_status(&mut command).ok()?));
    }
    Some(Row::from_samples(Part::Startup, "", Unit::Ms, samples, "").value)
}

fn startup_rows(ctx: &Ctx, home: &Home, rows: &mut Vec<Row>) -> Option<f64> {
    let size_mib = fs::metadata(&ctx.binary)
        .map(|meta| meta.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    let true_ms = spawn_floor(ctx.runs);
    let version = push_timed(
        rows,
        Part::Startup,
        "frank --version",
        home.sample(&["--version"], ctx.runs),
        |_| match true_ms {
            Some(floor) => format!(
                "process exec and dyld load of a {size_mib:.0} MiB binary; spawning `true` costs {floor:.1} ms on this host"
            ),
            None => format!("process exec and dyld load of a {size_mib:.0} MiB binary"),
        },
    )?;
    push_timed(
        rows,
        Part::Startup,
        "settings + profile load (frank profile list)",
        home.sample(&["profile", "list"], ctx.runs),
        |value| {
            format!(
                "disk reads and TOML parse of settings.toml and the profile folders; {} the --version run",
                above(value, version)
            )
        },
    );
    push_timed(
        rows,
        Part::Startup,
        "settings load (frank config show)",
        home.sample(&["config", "show"], ctx.runs),
        |value| {
            format!(
                "settings layer merge and origin tracking for every key; {} the --version run",
                above(value, version)
            )
        },
    );
    Some(version)
}

/// Returns the median of `frank prompt dump`, the floor the token count row is read against.
fn prompt_rows(ctx: &Ctx, home: &Home, version: Option<f64>, rows: &mut Vec<Row>) -> Option<f64> {
    let floor = version.unwrap_or(0.0);
    let dump_bytes = home.stdout(&["prompt", "dump"]).ok().and_then(|text| {
        text.lines().find_map(|line| {
            line.strip_prefix("total ")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    });
    let dump = push_timed(
        rows,
        Part::Prompt,
        "system prompt assembly (frank prompt dump)",
        home.sample(&["prompt", "dump"], ctx.runs),
        |value| {
            let size =
                dump_bytes.map_or_else(String::new, |bytes| format!(", {bytes} bytes assembled"));
            format!(
                "prompt asset reads, docs index and fingerprint{size}; {} the --version run",
                above(value, floor)
            )
        },
    );
    let seats_text = home.stdout(&["seats"]);
    let seat_count = seats_text.as_ref().map_or(0, |text| seat_names(text).len());
    push_timed(
        rows,
        Part::Prompt,
        "seat roster load (frank seats)",
        home.sample(&["seats"], ctx.runs),
        |value| {
            format!(
                "reads {seat_count} seat definitions and resolves their tool lists; {} the --version run",
                above(value, floor)
            )
        },
    );
    match seats_text {
        Ok(text) => {
            let names = seat_names(&text);
            for name in names.iter().take(MAX_SEATS) {
                seat_tokens_row(ctx, home, name, dump, rows);
            }
            if names.len() > MAX_SEATS {
                rows.push(Row::skipped(
                    Part::Prompt,
                    format!(
                        "token count + tool schemas, {} more seats",
                        names.len() - MAX_SEATS
                    ),
                    format!("bounded to {MAX_SEATS} seats to keep the slice short"),
                ));
            }
        }
        Err(error) => rows.push(Row::skipped(
            Part::Prompt,
            "token count + tool schemas per seat",
            format!("frank seats failed: {error:#}"),
        )),
    }
    dump
}

fn seat_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(' ')?;
            rest.starts_with('(').then(|| name.to_owned())
        })
        .collect()
}

fn seat_tokens_row(ctx: &Ctx, home: &Home, seat: &str, dump: Option<f64>, rows: &mut Vec<Row>) {
    let args = ["role", "show", seat, "--loaded"];
    let facts = home.stdout(&args).map(|text| loaded_facts(&text));
    push_timed(
        rows,
        Part::Prompt,
        &format!("token count + tool schemas, seat {seat} (frank role show --loaded)"),
        home.sample(&args, ctx.runs),
        |value| {
            let counted = match facts {
                Ok(Some((tokens, bytes, schema_tokens))) => {
                    format!(
                        "exact tokenizer over {bytes} bytes and {tokens} tokens, of which {schema_tokens} are tool schemas; "
                    )
                }
                _ => String::new(),
            };
            match dump {
                Some(dump) => format!("{counted}{} the prompt dump run", above(value, dump)),
                None => format!("{counted}no prompt dump run to read against"),
            }
        },
    );
}

/// `(total tokens, total bytes, tool_schemas tokens)` from the `--loaded` table.
fn loaded_facts(text: &str) -> Option<(u64, u64, u64)> {
    let total = text.lines().find(|line| line.starts_with("total"))?;
    let mut total_fields = total.split_whitespace().skip(1);
    let bytes = total_fields.next()?.parse().ok()?;
    let tokens = total_fields.next()?.parse().ok()?;
    let schemas = text.lines().find(|line| line.starts_with("tool_schemas"))?;
    let fields: Vec<&str> = schemas.split_whitespace().collect();
    let schema_tokens = fields.get(fields.len().checked_sub(2)?)?.parse().ok()?;
    Some((tokens, bytes, schema_tokens))
}

fn chat_rows(ctx: &Ctx, home: &Home, rows: &mut Vec<Row>) {
    let mut frames = Vec::new();
    let mut ready = Vec::new();
    let mut failure = None;
    for _ in 0..ctx.runs {
        let _ = home.time(&["daemon", "stop"]);
        match chat_sample(home) {
            Ok((frame, daemon)) => {
                frames.push(frame);
                ready.extend(daemon);
            }
            Err(error) => {
                failure = Some(format!("{error:#}"));
                break;
            }
        }
    }
    let _ = home.time(&["daemon", "stop"]);
    match failure {
        Some(why) => {
            rows.push(Row::skipped(Part::Startup, "chat first frame", why.clone()));
            rows.push(Row::skipped(
                Part::Startup,
                "chat cold daemon ready line",
                why,
            ));
        }
        None => {
            rows.push(Row::from_samples(
                Part::Startup,
                "chat first frame",
                Unit::Ms,
                frames,
                "chat process exec, terminal setup and the first ratatui draw over a pty; drawn before the daemon connects, so a daemon cold start does not move it",
            ));
            if ready.len() == ctx.runs {
                rows.push(Row::from_samples(
                    Part::Startup,
                    "chat cold daemon ready line",
                    Unit::Ms,
                    ready,
                    "chat spawns frank-daemon and waits on its 25 ms ready poll before drawing `daemon ready`; the daemon spawn row measures the same wait without the chat",
                ));
            } else {
                rows.push(Row::skipped(
                    Part::Startup,
                    "chat cold daemon ready line",
                    "the `daemon ready` line did not reach the pty within the limit",
                ));
            }
        }
    }
}

/// Matches of `needle` that start at or after `fresh`, so a scan of a growing buffer reads only
/// the bytes that arrived since the last one.
fn count_from(haystack: &[u8], needle: &[u8], fresh: usize) -> usize {
    let from = fresh.saturating_sub(needle.len() - 1);
    haystack[from..]
        .windows(needle.len())
        .enumerate()
        .filter(|(at, window)| from + at >= fresh && *window == needle)
        .count()
}

/// The queries crossterm and the chat send at start-up. A real terminal answers them; without
/// answers the chat waits out its own query timeouts and the frame time would measure those.
pub(super) fn answer_queries(buf: &[u8], fresh: usize, master: &mut File) -> std::io::Result<()> {
    for (pattern, reply) in [
        (&b"\x1b]11;?"[..], &b"\x1b]11;rgb:0000/0000/0000\x07"[..]),
        (&b"\x1b[c"[..], &b"\x1b[?62;c"[..]),
        (&b"\x1b[?u"[..], &b"\x1b[?0u"[..]),
        (&b"\x1b[6n"[..], &b"\x1b[1;1R"[..]),
    ] {
        for _ in 0..count_from(buf, pattern, fresh) {
            master.write_all(reply)?;
        }
    }
    Ok(())
}

/// Whether the terminal bytes, escape sequences removed, hold any drawn letter.
fn has_text(buf: &[u8]) -> bool {
    let mut at = 0;
    while at < buf.len() {
        match buf[at] {
            0x1b => match buf.get(at + 1) {
                Some(b'[') => {
                    at += 2;
                    while at < buf.len() && !(0x40..=0x7e).contains(&buf[at]) {
                        at += 1;
                    }
                    at += 1;
                }
                Some(b']') => {
                    at += 2;
                    while at < buf.len() && buf[at] != 0x07 && buf[at] != 0x1b {
                        at += 1;
                    }
                    at += if buf.get(at) == Some(&0x1b) { 2 } else { 1 };
                }
                _ => at += 2,
            },
            byte if byte.is_ascii_alphabetic() => return true,
            _ => at += 1,
        }
    }
    false
}

/// One `frank` chat started on a pty with a cold daemon: ms to the first drawn text, and ms to the
/// `daemon ready` line the chat draws once it has started the daemon.
fn chat_sample(home: &Home) -> anyhow::Result<(f64, Option<f64>)> {
    let (mut master, slave) = open_pty()?;
    let mut command = home.command(&[]);
    command
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: setsid and ioctl run in the forked child before exec and touch only its own session
    // and its fd 0, which is the pty slave.
    unsafe {
        command.pre_exec(|| {
            frank_proc::process_groups::lead_session()?;
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let start = Instant::now();
    let mut child = command.spawn().context("spawn the chat")?;
    drop(command);
    let mut buf = Vec::new();
    let mut frame = None;
    let mut daemon = None;
    let mut chunk = [0u8; 16384];
    while start.elapsed() < CHAT_FRAME_LIMIT && (frame.is_none() || daemon.is_none()) {
        let mut pfd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        if unsafe { libc::poll(&raw mut pfd, 1, 20) } <= 0 {
            continue;
        }
        let Ok(read) = master.read(&mut chunk) else {
            break;
        };
        if read == 0 {
            break;
        }
        let at = ms(start.elapsed());
        let fresh = buf.len();
        buf.extend_from_slice(&chunk[..read]);
        answer_queries(&buf, fresh, &mut master)?;
        if frame.is_none() && has_text(&buf) {
            frame = Some(at);
        }
        if daemon.is_none() && count_from(&buf, b"daemon ready", fresh) > 0 {
            daemon = Some(at);
        }
    }
    let _ = child.kill();
    // Exit drains the slave's pending output, which blocks until the master is read.
    let reaped = Instant::now();
    while reaped.elapsed() < Duration::from_secs(3) {
        let mut pfd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        if unsafe { libc::poll(&raw mut pfd, 1, 20) } > 0
            && !matches!(master.read(&mut chunk), Ok(read) if read > 0)
        {
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
    }
    drop(master);
    let _ = child.wait();
    match frame {
        Some(frame) => Ok((frame, daemon)),
        None => bail!(
            "the chat drew no text on a pty within {} s",
            CHAT_FRAME_LIMIT.as_secs()
        ),
    }
}

pub(super) fn open_pty() -> anyhow::Result<(File, OwnedFd)> {
    let size = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes the two descriptors and reads the winsize; a null name and termios
    // are allowed.
    let rc = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::addr_of!(size).cast_mut(),
        )
    };
    anyhow::ensure!(rc == 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: both descriptors are fresh from openpty and owned by nothing else.
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: `fd` is open and owned by `master` or `slave`.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        anyhow::ensure!(rc == 0, "fcntl: {}", std::io::Error::last_os_error());
    }
    Ok((master, slave))
}

fn daemon_rows(ctx: &Ctx, home: &Home, version: Option<f64>, rows: &mut Vec<Row>) {
    let floor = version.unwrap_or(0.0);
    let mut spawn = Vec::new();
    let mut stop = Vec::new();
    let mut failure = None;
    for _ in 0..ctx.runs {
        match home.time(&["daemon", "start"]) {
            Ok(started) => spawn.push(started),
            Err(error) => {
                failure = Some(format!("{error:#}"));
                let _ = home.time(&["daemon", "stop"]);
                break;
            }
        }
        match home.time(&["daemon", "stop"]) {
            Ok(stopped) => stop.push(stopped),
            Err(error) => {
                failure = Some(format!("{error:#}"));
                break;
            }
        }
    }
    let spawn_ms = match failure {
        Some(why) => {
            rows.push(Row::skipped(
                Part::Startup,
                "daemon spawn to ready",
                why.clone(),
            ));
            rows.push(Row::skipped(Part::Startup, "daemon stop", why));
            None
        }
        None => {
            let spawned = push_timed(
                rows,
                Part::Startup,
                "daemon spawn to ready (frank daemon start)",
                Ok(spawn),
                |value| {
                    format!(
                        "frank-daemon exec, its startup work and the 25 ms ready poll; {} the --version run, which is the client process alone",
                        above(value, floor)
                    )
                },
            );
            push_timed(
                rows,
                Part::Startup,
                "daemon stop (frank daemon stop)",
                Ok(stop),
                |value| {
                    format!(
                        "daemon exit and socket release behind the client process; {} the --version run",
                        above(value, floor)
                    )
                },
            );
            spawned
        }
    };
    if spawn_ms.is_some() && home.time(&["daemon", "start"]).is_ok() {
        push_timed(
            rows,
            Part::Startup,
            "daemon start, already running (frank daemon start)",
            home.sample(&["daemon", "start"], ctx.runs),
            |value| {
                format!(
                    "client process plus one socket status probe, no spawn; {} the --version run",
                    above(value, floor)
                )
            },
        );
        let _ = home.time(&["daemon", "stop"]);
    }
    rows.push(Row::skipped(
        Part::Startup,
        "daemon handover",
        "a handover replaces a daemon built from a different commit, and this run has one binary and one build id",
    ));
}

fn daemon_rpc_rows(ctx: &Ctx, home: &Home, prompt_dump: Option<f64>, rows: &mut Vec<Row>) {
    let skip_all = |rows: &mut Vec<Row>, why: &str| {
        for name in [
            "connect + hello",
            "request round trip (Op::Status)",
            "session open (Op::Open)",
            "attach (Op::Attach)",
            "panel feed first document",
            "panel feed update after a session open",
        ] {
            rows.push(Row::skipped(Part::DaemonRpc, name, why));
        }
    };
    let paths = match DaemonPaths::resolve("", &home.dir) {
        Ok(paths) => paths,
        Err(error) => return skip_all(rows, &format!("daemon paths: {error}")),
    };
    if let Err(error) = home.time(&["daemon", "start"]) {
        return skip_all(
            rows,
            &format!("the scratch daemon did not start: {error:#}"),
        );
    }
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build the client runtime")
        .map(|runtime| {
            runtime.block_on(rpc_rows(&paths.socket(), &home.dir, ctx.runs, prompt_dump))
        });
    let _ = home.time(&["daemon", "stop"]);
    match outcome {
        Ok(measured) => rows.extend(measured),
        Err(error) => skip_all(rows, &format!("{error:#}")),
    }
    rows.push(Row::skipped(
        Part::DaemonRpc,
        "feed fold of agent events",
        "the fold consumes a live turn's AgentEvent stream, and the only source is a model call, which costs tokens",
    ));
}

fn ms_since(start: Instant) -> f64 {
    ms(start.elapsed())
}

async fn rpc_rows(socket: &Path, cwd: &Path, runs: usize, prompt_dump: Option<f64>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut hello_ms = None;
    match connect_hello(socket, runs).await {
        Ok(samples) => {
            let row = Row::from_samples(
                Part::DaemonRpc,
                "connect + hello",
                Unit::Ms,
                samples,
                "unix socket connect, the accept on the daemon's single event loop and one JSON line each way",
            );
            hello_ms = Some(row.value);
            rows.push(row);
        }
        Err(error) => rows.push(Row::skipped(
            Part::DaemonRpc,
            "connect + hello",
            format!("{error:#}"),
        )),
    }
    match round_trips(socket).await {
        Ok(samples) => {
            let mut row = Row::from_samples(
                Part::DaemonRpc,
                "request round trip (Op::Status)",
                Unit::Ms,
                samples,
                String::new(),
            );
            row.limiter = format!(
                "one JSON line each way over a unix socket on a handshaken connection, {ROUND_TRIPS} calls; the daemon builds a status row and the client parses it, nothing touches disk"
            );
            rows.push(row);
        }
        Err(error) => rows.push(Row::skipped(
            Part::DaemonRpc,
            "request round trip (Op::Status)",
            format!("{error:#}"),
        )),
    }
    let request = OpenRequest {
        cwd: cwd.to_owned(),
        max_bytes: None,
        target: Target::New,
        session_dir: None,
        session_id: None,
        no_session: true,
        model: None,
        trust: Some(false),
        thinking: None,
        approval_mode: None,
        name: None,
        profile: None,
        interactive: false,
        build: None,
        enabled_models: None,
        no_context_files: false,
        no_skills: false,
        no_prompt_templates: false,
        no_themes: false,
        no_extensions: false,
        no_mcp: false,
        offline: false,
        mcp_servers: Vec::new(),
    };
    let opened = open_sessions(socket, &request, runs).await;
    let mut open_ms = None;
    let ids = match opened {
        Ok((samples, ids)) => {
            let mut row = Row::from_samples(
                Part::DaemonRpc,
                "session open (Op::Open, new, no journal)",
                Unit::Ms,
                samples,
                String::new(),
            );
            row.limiter = match prompt_dump {
                Some(dump) => format!(
                    "the daemon builds the session in-process: prompt assets, tool definitions and model resolve; a fresh process assembling the prompt alone takes {dump:.1} ms"
                ),
                None => "the daemon builds the session in-process: prompt assets, tool definitions and model resolve".to_owned(),
            };
            open_ms = Some(row.value);
            rows.push(row);
            ids
        }
        Err(error) => {
            let why = format!("{error:#}");
            for name in [
                "session open (Op::Open, new, no journal)",
                "attach (Op::Attach)",
            ] {
                rows.push(Row::skipped(Part::DaemonRpc, name, why.clone()));
            }
            Vec::new()
        }
    };
    if !ids.is_empty() {
        match attaches(socket, &ids).await {
            Ok((samples, messages)) => {
                let mut row = Row::from_samples(
                    Part::DaemonRpc,
                    "attach (Op::Attach)",
                    Unit::Ms,
                    samples,
                    String::new(),
                );
                row.limiter = format!(
                    "the daemon builds a SessionSnapshot of {messages} messages and writes it as one JSON line; includes one hello round trip, and a bare connect + hello is {:.2} ms",
                    hello_ms.unwrap_or(f64::NAN)
                );
                rows.push(row);
            }
            Err(error) => rows.push(Row::skipped(
                Part::DaemonRpc,
                "attach (Op::Attach)",
                format!("{error:#}"),
            )),
        }
    }
    match feeds(socket, &request, runs).await {
        Ok(feed) => {
            if let Some(first) = feed.first {
                let mut row = Row::from_samples(
                    Part::DaemonRpc,
                    "panel feed first document",
                    Unit::Ms,
                    first,
                    String::new(),
                );
                row.limiter = format!(
                    "subscribe, then the daemon folds its sessions into one {} byte panel document and writes it; hello and subscribe are two round trips of it",
                    feed.bytes
                );
                rows.push(row);
            } else {
                rows.push(Row::skipped(
                    Part::DaemonRpc,
                    "panel feed first document",
                    format!(
                        "no document within {} s of subscribing",
                        FEED_WAIT.as_secs()
                    ),
                ));
            }
            if feed.update.is_empty() {
                rows.push(Row::skipped(
                    Part::DaemonRpc,
                    "panel feed update after a session open",
                    format!(
                        "no document within {} s of a session open",
                        FEED_WAIT.as_secs()
                    ),
                ));
            } else {
                let mut row = Row::from_samples(
                    Part::DaemonRpc,
                    "panel feed update after a session open",
                    Unit::Ms,
                    feed.update,
                    String::new(),
                );
                row.limiter = format!(
                    "includes the open itself ({:.1} ms median) and then the wait for the next `panel.sampleMs` tick, which rebuilds the whole {} byte document for each subscriber",
                    open_ms.unwrap_or(f64::NAN),
                    feed.bytes
                );
                rows.push(row);
            }
        }
        Err(error) => {
            let why = format!("{error:#}");
            for name in [
                "panel feed first document",
                "panel feed update after a session open",
            ] {
                rows.push(Row::skipped(Part::DaemonRpc, name, why.clone()));
            }
        }
    }
    rows
}

async fn connect_hello(socket: &Path, runs: usize) -> anyhow::Result<Vec<f64>> {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs.max(10) {
        let start = Instant::now();
        let mut client = UnixClient::connect(socket).await?;
        client.hello().await?;
        samples.push(ms_since(start));
    }
    Ok(samples)
}

async fn round_trips(socket: &Path) -> anyhow::Result<Vec<f64>> {
    let mut client = UnixClient::connect(socket).await?;
    client.hello().await?;
    let mut samples = Vec::with_capacity(ROUND_TRIPS);
    for _ in 0..ROUND_TRIPS {
        let start = Instant::now();
        match client.call(Op::Status(commands::status::Status {})).await? {
            ServerMsg::DaemonStatus { .. } => samples.push(ms_since(start)),
            other => bail!("expected a daemon status reply, got {other:?}"),
        }
    }
    Ok(samples)
}

async fn open_sessions(
    socket: &Path,
    request: &OpenRequest,
    runs: usize,
) -> anyhow::Result<(Vec<f64>, Vec<String>)> {
    let mut samples = Vec::with_capacity(runs);
    let mut ids = Vec::with_capacity(runs);
    for _ in 0..runs {
        let mut client = UnixClient::connect(socket).await?;
        let start = Instant::now();
        let snapshot = client.open(request.clone(), None).await?;
        samples.push(ms_since(start));
        ids.push(snapshot.id);
    }
    Ok((samples, ids))
}

async fn attaches(socket: &Path, ids: &[String]) -> anyhow::Result<(Vec<f64>, usize)> {
    let mut samples = Vec::with_capacity(ids.len());
    let mut messages = 0;
    for id in ids {
        let mut client = UnixClient::connect(socket).await?;
        let start = Instant::now();
        let snapshot = client.attach(id, None).await?;
        samples.push(ms_since(start));
        messages = snapshot.messages.len();
    }
    Ok((samples, messages))
}

struct Feeds {
    first: Option<Vec<f64>>,
    update: Vec<f64>,
    bytes: usize,
}

async fn next_feed(client: &mut UnixClient) -> anyhow::Result<Option<usize>> {
    loop {
        match tokio::time::timeout(FEED_WAIT, client.next_msg()).await {
            Err(_) => return Ok(None),
            Ok(message) => match message? {
                Some(ServerMsg::Feed { state }) => {
                    return Ok(Some(serde_json::to_string(&*state)?.len()));
                }
                Some(_) => {}
                None => bail!("the daemon closed the feed connection"),
            },
        }
    }
}

async fn drain_quiet(client: &mut UnixClient) {
    while let Ok(Ok(Some(_))) = tokio::time::timeout(FEED_QUIET, client.next_msg()).await {}
}

async fn feeds(socket: &Path, request: &OpenRequest, runs: usize) -> anyhow::Result<Feeds> {
    let mut first = Vec::new();
    let mut update = Vec::new();
    let mut bytes = 0;
    for _ in 0..runs {
        let mut subscriber = UnixClient::connect(socket).await?;
        let start = Instant::now();
        subscriber.subscribe().await?;
        if let Some(size) = next_feed(&mut subscriber).await? {
            first.push(ms_since(start));
            bytes = size;
        }
        drain_quiet(&mut subscriber).await;
        let waiting = tokio::spawn(async move {
            let seen = next_feed(&mut subscriber).await;
            (seen, Instant::now())
        });
        let mut opener = UnixClient::connect(socket).await?;
        let start = Instant::now();
        opener.open(request.clone(), None).await?;
        let (seen, at) = waiting.await.context("feed reader task")?;
        if let Some(size) = seen? {
            update.push(ms(at.duration_since(start)));
            bytes = size;
        }
    }
    Ok(Feeds {
        first: (!first.is_empty()).then_some(first),
        update,
        bytes,
    })
}
