//! Bench slice: joining a session that is already running, the pick `/resume` makes.
//!
//! Four phases in the order the chat meets them, measured on the binary that runs the bench: the
//! daemon's `switch_session`, the `mirror` reply that carries the whole transcript, the transcript
//! rows rebuilt on the UI thread, and the first frame drawn after them. The last row drives the real
//! chat over a pty from the Enter keypress to the history on screen, so a cost the split misses
//! still lands in it. The sidebar column's first draw is measured apart, because it happens on
//! that same frame.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use frank_runtime::runtime::setup::Setup;
use frank_settings::chat::TimestampZone;
use frank_rpc::client::UnixClient;
use frank_rpc::commands::{self, entries::Op, open::OpenRequest};
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::{ServerMsg, Target};
use frank_tui::scroll::ScrollView;
use frank_tui_chat::chat::{ChatScreen, ContextCounts, Entry, FooterData, Look, PendingRows, draw};
use frank_types::Message;
use ratatui::{Terminal, backend::TestBackend};

use super::sessions::journal;
use super::startup::{Home, answer_queries, open_pty, prepare};
use super::{Ctx, Part, Row, Unit, ms};
use self::attach_moved::{contains, printable};

#[path = "attach_moved.rs"]
mod attach_moved;

const ATTACH_SIZES: [usize; 2] = [1_000, 10_000];
const CHAT_LIMIT: Duration = Duration::from_secs(60);
/// How long after the pick's Enter a key is typed for the freeze row: an earlier issue measured a key
/// pressed 11 ms after Enter, and it painted at 672-1293 ms.
const KEY_AFTER: Duration = Duration::from_millis(11);
/// The key the freeze row types. A single character lands in the input row, so the next frame the
/// chat paints carries it; it never reaches the model, because the chat is killed.
const KEY: &[u8] = b"z";
const PICK_LIMIT: Duration = Duration::from_secs(20);
/// The provider row the bench points every model call at: a loopback stub, never a real provider.
const STUB_PROVIDER: &str = "bench-stub";
const STUB_MODEL: &str = "bench-stub/stub-1";
const STUB_CHUNKS: usize = 100;
const STUB_GAP: Duration = Duration::from_millis(50);
/// Each chunk carries its index, so the reply never repeats one unit long enough for the loop guard
/// to abort the attempt before the stream runs its course.
const STUB_WORD: &str = "alpha";
/// How long the reply streams before the key is typed, so the key lands while the turn is live.
const STREAMING_SETTLE: Duration = Duration::from_millis(200);
const TYPING_ROW: &str = "typing: key to echo while a turn streams";
const TUI_COLS: u16 = 160;
const TUI_ROWS: u16 = 50;
const SIDEBAR_WIDTH: u16 = 46;

pub fn measure(ctx: &Ctx) -> Vec<Row> {
    let home = Home {
        binary: &ctx.binary,
        dir: ctx.scratch.join("attach"),
    };
    if let Err(error) = prepare(ctx, &home.dir) {
        let why = format!("could not prepare the scratch agent dir: {error:#}");
        return skipped_all(&why);
    }
    let _stub = match LoopbackStub::start(STUB_CHUNKS, STUB_GAP).and_then(|stub| {
        point_at_stub(&home.dir, stub.port)?;
        Ok(stub)
    }) {
        Ok(stub) => stub,
        Err(error) => {
            return skipped_all(&format!(
                "could not point the agent dir at a loopback stub: {error:#}"
            ));
        }
    };
    let _ = home.time(&["daemon", "stop"]);
    let mut rows = Vec::new();
    let mut journals = Vec::new();
    for count in ATTACH_SIZES {
        match attach_journal(ctx, count) {
            Ok(path) => journals.push((count, path)),
            Err(error) => rows.push(Row::skipped(
                Part::Tui,
                format!("attach: enter to history {count} entries"),
                format!("{error:#}"),
            )),
        }
    }
    let rpc = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|runtime| runtime.block_on(rpc_rows(ctx, &home, &journals)));
    match rpc.unwrap_or_else(|error| Err(anyhow::anyhow!("client runtime: {error}"))) {
        Ok(found) => rows.extend(found),
        Err(error) => {
            let why = format!("{error:#}");
            for (count, _) in &journals {
                rows.push(Row::skipped(
                    Part::DaemonRpc,
                    format!("attach: switch_session {count} entries"),
                    why.clone(),
                ));
                rows.push(Row::skipped(
                    Part::DaemonRpc,
                    format!("attach: mirror reply {count} entries"),
                    why.clone(),
                ));
            }
        }
    }
    let setup = Setup::load(None).map_err(|error| format!("{error:#}"));
    for (count, path) in &journals {
        rows.extend(replay_rows(ctx, setup.as_ref().ok(), *count, path));
    }
    rows.extend(pty_rows(ctx, &home, &journals));
    rows.extend(clear_rows(ctx, &home, &journals));
    rows.push(typing_row(ctx, &home));
    rows.push(sidebar_row(ctx));
    let _ = home.time(&["daemon", "stop"]);
    rows
}

fn skipped_all(why: &str) -> Vec<Row> {
    let mut rows: Vec<Row> = ATTACH_SIZES
        .iter()
        .flat_map(|count| {
            [
                Part::Tui,
                Part::Tui,
                Part::Tui,
                Part::DaemonRpc,
                Part::DaemonRpc,
            ]
            .into_iter()
            .zip([
                format!("attach: enter to history {count} entries"),
                format!("attach: key after enter {count} entries"),
                format!("attach: rows rebuilt {count} entries"),
                format!("attach: switch_session {count} entries"),
                format!("attach: mirror reply {count} entries"),
            ])
        })
        .map(|(part, name)| Row::skipped(part, name, why))
        .collect();
    rows.extend(ATTACH_SIZES.iter().map(|count| {
        Row::skipped(
            Part::Tui,
            format!("new: enter to cleared {count} entries"),
            why,
        )
    }));
    rows.push(Row::skipped(Part::Tui, TYPING_ROW, why));
    rows.push(Row::skipped(Part::Tui, "attach: sidebar first draw", why));
    rows
}

/// The sized journal and its picker dir: each size has its own dir, holding the sized journal and a
/// 2-message anchor. The anchor's timestamps are the lowest, so the picked journal is the top row of
/// the `/resume` picker, which sorts by each session's newest message timestamp.
fn attach_journal(ctx: &Ctx, count: usize) -> anyhow::Result<PathBuf> {
    let dir = pick_dir(ctx, count);
    fs::create_dir_all(&dir)?;
    let staging = ctx.scratch.join("attach-staging");
    let path = journal(&dir, &staging, count, None)?;
    let anchor = journal(&dir, &staging, 2, None)?;
    fs::rename(anchor, dir.join("anchor.jsonl"))?;
    Ok(path)
}

fn pick_dir(ctx: &Ctx, count: usize) -> PathBuf {
    ctx.scratch.join("attach-sessions").join(count.to_string())
}

/// The chat's args to open the picker dir of `count`: the picker lists only that dir.
fn pick_args(ctx: &Ctx, count: usize) -> Vec<String> {
    let dir = pick_dir(ctx, count);
    vec![
        "--session-dir".to_owned(),
        dir.to_string_lossy().into_owned(),
        "--session".to_owned(),
        dir.join("anchor.jsonl").to_string_lossy().into_owned(),
    ]
}

/// The daemon's own work for the two requests the chat sends in order on a pick.
async fn rpc_rows(
    ctx: &Ctx,
    home: &Home<'_>,
    journals: &[(usize, PathBuf)],
) -> anyhow::Result<Vec<Row>> {
    home.time(&["daemon", "start"])?;
    let socket = DaemonPaths::resolve("", &home.dir)
        .context("daemon paths")?
        .socket();
    let mut rows = Vec::new();
    for (count, path) in journals {
        let mut switches = Vec::with_capacity(ctx.runs);
        let mut mirrors = Vec::with_capacity(ctx.runs);
        let mut bytes = 0;
        let mut bytes_text = String::new();
        for _ in 0..ctx.runs {
            let mut client = UnixClient::connect(&socket).await?;
            let request = OpenRequest {
                cwd: home.dir.clone(),
                target: Target::New,
                session_dir: None,
                session_id: None,
                no_session: false,
                model: None,
                trust: Some(false),
                thinking: None,
                approval_mode: None,
                name: None,
                profile: None,
                interactive: false,
                build: None,
                max_bytes: None,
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
            client.open(request, None).await?;
            let switch = serde_json::json!({
                "type": "switch_session",
                "session": path.to_string_lossy(),
            });
            let start = Instant::now();
            match client
                .call(Op::Rpc(commands::rpc::Rpc {
                    command: switch.to_string(),
                }))
                .await?
            {
                ServerMsg::Rpc { response, .. } if response.success => {
                    switches.push(ms(start.elapsed()));
                }
                other => bail!("switch_session answered {other:?}"),
            }
            // The line the chat's pick sends: the base view, which is the transcript once. The
            // entries, the branch and the fork rows are asked for only by a view that draws them.
            let mirror = serde_json::json!({
                "type": "mirror",
                "builtin": Vec::<String>::new(),
                "parts": {"tree": false, "branch": false, "fork": false},
            });
            let start = Instant::now();
            match client
                .call(Op::Rpc(commands::rpc::Rpc {
                    command: mirror.to_string(),
                }))
                .await?
            {
                ServerMsg::Rpc { response, .. } if response.success => {
                    mirrors.push(ms(start.elapsed()));
                    let data = response.data.unwrap_or_default();
                    bytes = mirror_bytes(&data);
                    bytes_text = mirror_text(&data);
                    ensure_messages(&data, *count)?;
                }
                other => bail!("mirror answered {other:?}"),
            }
        }
        let mirror = Row::from_samples(
            Part::DaemonRpc,
            format!("attach: mirror reply {count} entries"),
            Unit::Ms,
            mirrors,
            format!(
                "{:.1} MiB of JSON built by the daemon and parsed by the client: {}",
                bytes as f64 / 1_048_576.0,
                bytes_text
            ),
        );
        rows.push(Row::from_samples(
            Part::DaemonRpc,
            format!("attach: switch_session {count} entries"),
            Unit::Ms,
            switches,
            format!(
                "the daemon rebuilds the whole agent from the session file (settings, skills, prompt, tools, model, MCP servers) and then reads the {count}-entry journal"
            ),
        ));
        rows.push(mirror);
    }
    Ok(rows)
}

fn mirror_bytes(data: &serde_json::Value) -> usize {
    [
        "messages",
        "control",
        "roster",
        "entries",
        "branchMessages",
        "forkMessages",
    ]
    .iter()
    .map(|key| data.get(*key).map_or(0, |value| value.to_string().len()))
    .sum()
}

/// The whole reply's size and each transcript field's, so a run names where the bytes went.
fn mirror_text(data: &serde_json::Value) -> String {
    let total = data.to_string().len();
    let fields: Vec<String> = [
        "messages",
        "control",
        "roster",
        "entries",
        "branchMessages",
        "forkMessages",
    ]
    .iter()
    .map(|key| {
        let bytes = data.get(*key).map_or(0, |value| value.to_string().len());
        format!("{key} {bytes} B")
    })
    .collect();
    format!("the reply {total} B; {}", fields.join(", "))
}

fn ensure_messages(data: &serde_json::Value, count: usize) -> anyhow::Result<()> {
    let messages = data
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    anyhow::ensure!(
        messages > 0 && messages >= count / 2,
        "the mirror carried {messages} of {count} messages"
    );
    Ok(())
}

/// The rows the chat rebuilds on its own thread when a pick lands, then the first frame over them.
fn replay_rows(ctx: &Ctx, setup: Option<&Setup>, count: usize, path: &Path) -> Vec<Row> {
    let mut rows = Vec::new();
    let (messages, entries) = match read_journal(path) {
        Ok(found) => found,
        Err(error) => {
            let why = format!("{error:#}");
            for name in [
                format!("attach: rows rebuilt {count} entries"),
                format!("attach: first frame cold {count} entries"),
            ] {
                rows.push(Row::skipped(Part::Tui, name, why.clone()));
            }
            return rows;
        }
    };
    let Some(look) = setup.and_then(|setup| bench_look(ctx, setup)) else {
        let why = "Setup::load failed, so the chat look is unavailable".to_owned();
        for name in [
            format!("attach: rows rebuilt {count} entries"),
            format!("attach: first frame cold {count} entries"),
        ] {
            rows.push(Row::skipped(Part::Tui, name, why.clone()));
        }
        return rows;
    };
    let mut rebuild = Vec::with_capacity(ctx.runs);
    let mut frame = Vec::with_capacity(ctx.runs);
    for run in 0..ctx.runs {
        let mut state = frank_chat_state::state::ChatState::new(
            TimestampZone::Local,
            "bench/model".to_owned(),
            1,
            "esc".to_owned(),
        );
        let start = Instant::now();
        state.seed_rosters(&messages, None);
        state.note_compactions(&entries);
        state.replace_history(&messages, None, 0);
        rebuild.push(ms(start.elapsed()));
        let width = TUI_COLS - u16::try_from(run % 7).unwrap_or(0);
        frame.push(paint_cold(&state.entries, &look, width));
    }
    rows.push(Row::from_samples(
        Part::Tui,
        format!("attach: rows rebuilt {count} entries"),
        Unit::Ms,
        rebuild,
        "seed_rosters over the branch, note_compactions over the tree, then replay_rows: a full clone of each vector and one row built per message, on the thread that paints",
    ));
    rows.push(Row::from_samples(
        Part::Tui,
        format!("attach: first frame cold {count} entries"),
        Unit::Ms,
        frame,
        "every rebuilt row wrapped and styled for a window with no row cache, then the frame painted",
    ));
    rows
}

fn read_journal(
    path: &Path,
) -> anyhow::Result<(Vec<Message>, Vec<frank_session::session::SessionEntry>)> {
    let session = frank_session::session::SessionManager::open(path)?;
    Ok((
        session.build_session_context(None)?.messages,
        session
            .entries()?
            .into_iter()
            .map(std::borrow::Cow::into_owned)
            .collect(),
    ))
}

fn bench_look(ctx: &Ctx, setup: &Setup) -> Option<Look> {
    let prefs = frank_chat_state::prefs::ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &ctx.scratch,
        setup.run_off.themes,
    )
    .ok()?
    .0;
    let (look, _) =
        frank_chat_state::look_map::look_resolved(&prefs, &setup.app.text_table, &ctx.scratch).ok()?;
    Some(look)
}

fn paint_cold(entries: &[Entry], look: &Look, width: u16) -> f64 {
    let mut terminal =
        Terminal::new(TestBackend::new(width, TUI_ROWS)).unwrap_or_else(|never| match never {});
    let scroll = ScrollView::new(1);
    let input: [String; 0] = [];
    let input_scroll = std::cell::Cell::new(0);
    let screen = ChatScreen {
        entries,
        startup: None,
        entry_revs: &[],
        turn_folds: &[],
        turn_lines: &[],
        input: &input,
        input_keywords: &[],
        cursor: (0, 0),
        input_scroll: &input_scroll,
        vim: None,
        busy: None,
        hint: None,
        expanded_thinking: false,
        expanded_bodies: false,
        footer: footer(),
        pending: PendingRows::default(),
        popup: None,
        popup_files: false,
        scroll: &scroll,
        earlier: false,
        tree: None,
        ask: None,
        approval: None,
        panel: None,
        btw_card: None,
        issue_card: None,
        issue_shape: frank_tui_chat::chat::IssueShape::default(),
        side_strip: None,
        composer_focused: true,
        fx: frank_tui::fx::FxAnchors::default(),
        selection: None,
    };
    let start = Instant::now();
    if terminal
        .draw(|frame| {
            draw(frame, &screen, look, "", "", "");
        })
        .is_err()
    {
        return f64::NAN;
    }
    ms(start.elapsed())
}

fn footer() -> FooterData {
    FooterData {
        session_tokens: None,
        busy: false,
        spinner_frame: 0,
        activity_frame: 0,
        tabs: Vec::new(),
        elapsed_secs: None,
        model: "bench/model".to_owned(),
        reasoning: None,
        daemon_activity: None,
        delegation: None,
        orchestrated: false,
        pool: None,
        activities: Vec::new(),
        activity_index: 0,
        session: None,
        usage: None,
        lanes: 0,
        clock: None,
        vim_label: None,
        ctx: Some(ContextCounts {
            used: 40_000,
            limit: 200_000,
            used_text: "40k".to_owned(),
            limit_text: "200k".to_owned(),
        }),
        cost_nano: Some(1_000_000),
        ttft_ms: Some(400),
        prefill_tps: Some(4000.0),
        decode_tps: Some(60.0),
        total_tps: Some(50.0),
        git: None,
        plan: false,
        loop_label: None,
        goal_label: None,
        daemon_label: None,
        profile: None,
        child: None,
    }
}

/// Enter on the picker's top row to that session's history on screen, in the real chat.
fn pty_rows(ctx: &Ctx, home: &Home<'_>, journals: &[(usize, PathBuf)]) -> Vec<Row> {
    let mut rows = Vec::new();
    for (count, _) in journals {
        let needle = format!("step {}: inspect", count.saturating_sub(1));
        let args = pick_args(ctx, *count);
        let mut samples = Vec::with_capacity(ctx.runs);
        let mut failure = None;
        for _ in 0..ctx.runs {
            match pty_sample(home, &args, &needle, None) {
                Ok(elapsed) => samples.push(elapsed),
                Err(error) => {
                    failure = Some(format!("{error:#}"));
                    break;
                }
            }
        }
        let name = format!("attach: enter to history {count} entries");
        match failure {
            Some(why) => rows.push(Row::skipped(Part::Tui, name, why)),
            None => rows.push(Row::from_samples(
                Part::Tui,
                name,
                Unit::Ms,
                samples,
                "the whole pick on the real chat over a pty: the Enter keypress to the last message of the history painted",
            )),
        }
        let name = format!("attach: key after enter {count} entries");
        match key_samples(home, &args, &needle, ctx.runs) {
            Err(why) => rows.push(Row::skipped(Part::Tui, name, why)),
            Ok(samples) => rows.push(Row::from_samples(
                Part::Tui,
                name,
                Unit::Ms,
                samples,
                "a key typed 11 ms after the pick's Enter, to the first frame the chat paints after it: the window where the loop is away from its keys",
            )),
        }
    }
    rows
}

/// The freeze row's samples: one chat per run, the pick's Enter, a key 11 ms later, and the frame
/// that answers it.
fn key_samples(
    home: &Home<'_>,
    args: &[String],
    needle: &str,
    runs: usize,
) -> std::result::Result<Vec<f64>, String> {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        match pty_sample(home, args, needle, Some(KEY_AFTER)) {
            Ok(elapsed) => samples.push(elapsed),
            Err(error) => return Err(format!("{error:#}")),
        }
    }
    Ok(samples)
}

/// A chat on a pty, drawn once: the master end, the child, and every byte read from the master.
struct Chat {
    master: std::fs::File,
    child: Child,
    buf: Vec<u8>,
}

fn spawn_chat(home: &Home<'_>, args: &[String]) -> anyhow::Result<Chat> {
    let (master, slave) = open_pty()?;
    let mut command = home.command(&args.iter().map(String::as_str).collect::<Vec<_>>());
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
    let child = command.spawn().context("spawn the chat")?;
    drop(command);
    let mut chat = Chat {
        master,
        child,
        buf: Vec::new(),
    };
    let drawn = read_until(&mut chat.master, &mut chat.buf, 0, b"", CHAT_LIMIT)?;
    anyhow::ensure!(drawn.is_some(), "the chat drew nothing on the pty in 60 s");
    Ok(chat)
}

/// Opens `/resume` and presses Enter on its top row. The pick's Enter is the last byte written.
fn resume_top(chat: &mut Chat) -> anyhow::Result<()> {
    // The completion list takes the first Enter when it is open, so a second one runs the command.
    // The picker's own key hint is what says it is up: a row's label is the session's name when it
    // has one, so the row text is not a reliable needle.
    chat.master
        .write_all(b"/resume\r")
        .context("type /resume")?;
    let mut open = read_until(
        &mut chat.master,
        &mut chat.buf,
        0,
        b"Enter select",
        PICK_LIMIT,
    )?;
    if open.is_none() {
        chat.master.write_all(b"\r").context("run /resume")?;
        open = read_until(
            &mut chat.master,
            &mut chat.buf,
            0,
            b"Enter select",
            PICK_LIMIT,
        )?;
    }
    anyhow::ensure!(open.is_some(), "the /resume picker never opened");
    chat.master.write_all(b"\r").context("pick the session")?;
    Ok(())
}

/// Kills the chat and drains the pty until it exits, since exit blocks on unread output.
fn finish(chat: Chat) {
    let Chat {
        mut master,
        mut child,
        ..
    } = chat;
    let _ = child.kill();
    // Exit drains the slave's pending output, which blocks until the master is read.
    let mut chunk = [0u8; 65536];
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
}

fn pty_sample(
    home: &Home<'_>,
    args: &[String],
    needle: &str,
    key_after: Option<Duration>,
) -> anyhow::Result<f64> {
    let mut chat = spawn_chat(home, args)?;
    let outcome = pick_timed(&mut chat, needle, key_after);
    finish(chat);
    outcome
}

fn pick_timed(chat: &mut Chat, needle: &str, key_after: Option<Duration>) -> anyhow::Result<f64> {
    resume_top(chat)?;
    let (found, elapsed) = match key_after {
        // The pick's own wait: Enter to the last message of the history on screen.
        None => {
            let from = chat.buf.len();
            let at = Instant::now();
            let found = read_until(
                &mut chat.master,
                &mut chat.buf,
                from,
                needle.as_bytes(),
                CHAT_LIMIT,
            )?;
            (found, ms(at.elapsed()))
        }
        // The freeze: a key typed while the pick runs, to the first byte the chat paints after it.
        Some(delay) => {
            std::thread::sleep(delay);
            let from = chat.buf.len();
            let at = Instant::now();
            chat.master
                .write_all(KEY)
                .context("type a key during the pick")?;
            // The key itself is the needle: it lands in the input row, so the frame that carries it
            // is the frame that answered the key. The bench's journal holds no `z`.
            let painted = read_until(&mut chat.master, &mut chat.buf, from, KEY, CHAT_LIMIT)?;
            (painted, ms(at.elapsed()))
        }
    };
    match found {
        Some(_) => Ok(elapsed),
        None => bail!("the picked session's history never reached the screen in 60 s"),
    }
}

/// The time from `/new` typed in a chat that just picked the `needle` session, to the "New session
/// started" status on screen.
fn clear_sample(home: &Home<'_>, args: &[String], needle: &str) -> anyhow::Result<f64> {
    let mut chat = spawn_chat(home, args)?;
    let outcome = clear_timed(&mut chat, needle);
    finish(chat);
    outcome
}

fn clear_timed(chat: &mut Chat, needle: &str) -> anyhow::Result<f64> {
    resume_top(chat)?;
    let from = chat.buf.len();
    let picked = read_until(
        &mut chat.master,
        &mut chat.buf,
        from,
        needle.as_bytes(),
        CHAT_LIMIT,
    )?;
    anyhow::ensure!(
        picked.is_some(),
        "the picked session's history never reached the screen in 60 s"
    );
    let from = chat.buf.len();
    chat.master.write_all(b"/new\r").context("type /new")?;
    let at = Instant::now();
    let cleared = read_until(
        &mut chat.master,
        &mut chat.buf,
        from,
        b"ion started",
        CHAT_LIMIT,
    )?;
    let elapsed = ms(at.elapsed());
    anyhow::ensure!(cleared.is_some(), "/new never started a session in 60 s");
    Ok(elapsed)
}

/// The time from a key typed while the stub's reply streams to the key's echo on screen.
/// The chat runs `--no-session`, so its reply streams into a session in memory that no picker row
/// reads.
fn typing_sample(home: &Home<'_>) -> anyhow::Result<f64> {
    let mut chat = spawn_chat(home, &["--no-session".to_owned()])?;
    let outcome = typing_timed(&mut chat);
    finish(chat);
    outcome
}

fn typing_timed(chat: &mut Chat) -> anyhow::Result<f64> {
    chat.master.write_all(b"hi\r").context("type a prompt")?;
    // The stub's own word, not the `replying` label: a label can be painted as cells that differ
    // from the frame before it, so the label's text never reaches the pty whole.
    let streaming = read_until(
        &mut chat.master,
        &mut chat.buf,
        0,
        STUB_WORD.as_bytes(),
        CHAT_LIMIT,
    )?;
    anyhow::ensure!(streaming.is_some(), "no reply streamed in 60 s");
    std::thread::sleep(STREAMING_SETTLE);
    let from = chat.buf.len();
    let at = Instant::now();
    chat.master
        .write_all(KEY)
        .context("type a key mid-stream")?;
    let echoed = read_until(&mut chat.master, &mut chat.buf, from, KEY, CHAT_LIMIT)?;
    let elapsed = ms(at.elapsed());
    anyhow::ensure!(echoed.is_some(), "the key never echoed in 60 s");
    Ok(elapsed)
}

/// `/new` from a chat that has just picked each journal, timed to the status that answers it.
fn clear_rows(ctx: &Ctx, home: &Home<'_>, journals: &[(usize, PathBuf)]) -> Vec<Row> {
    let mut rows = Vec::new();
    for (count, _) in journals {
        let needle = format!("step {}: inspect", count.saturating_sub(1));
        let name = format!("new: enter to cleared {count} entries");
        let args = pick_args(ctx, *count);
        let mut samples = Vec::with_capacity(ctx.runs);
        let mut failure = None;
        for _ in 0..ctx.runs {
            match clear_sample(home, &args, &needle) {
                Ok(elapsed) => samples.push(elapsed),
                Err(error) => {
                    failure = Some(format!("{error:#}"));
                    break;
                }
            }
        }
        match failure {
            Some(why) => rows.push(Row::skipped(Part::Tui, name, why)),
            None => rows.push(Row::from_samples(
                Part::Tui,
                name,
                Unit::Ms,
                samples,
                "the /new the chat runs after a pick of the N-entry session, from the Enter of /new to the New session status on screen",
            )),
        }
    }
    rows
}

fn typing_row(ctx: &Ctx, home: &Home<'_>) -> Row {
    let mut samples = Vec::with_capacity(ctx.runs);
    for _ in 0..ctx.runs {
        match typing_sample(home) {
            Ok(elapsed) => samples.push(elapsed),
            Err(error) => return Row::skipped(Part::Tui, TYPING_ROW, format!("{error:#}")),
        }
    }
    Row::from_samples(
        Part::Tui,
        TYPING_ROW,
        Unit::Ms,
        samples,
        "a key typed while the chat streams a reply from the bench's loopback stub, from the key to its echo on screen",
    )
}

/// A loopback SSE server that answers every chat request with a long streamed reply. Dropping it
/// stops the accept loop and every stream still running.
pub(super) struct LoopbackStub {
    pub(super) port: u16,
    stop: Arc<AtomicBool>,
}

impl LoopbackStub {
    pub(super) fn start(chunks: usize, gap: Duration) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("bind the loopback stub")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let flag = Arc::clone(&flag);
                        std::thread::spawn(move || serve_stream(stream, &flag, chunks, gap));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Ok(Self { port, stop })
    }
}

impl Drop for LoopbackStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve_stream(mut stream: TcpStream, stop: &AtomicBool, chunks: usize, gap: Duration) {
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let reply = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    if stream.write_all(reply.as_bytes()).is_err() {
        return;
    }
    let frame = |value: serde_json::Value| format!("data: {value}\n\n");
    for index in 0..chunks {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let text = format!("{index} {STUB_WORD} beta ");
        let chunk = serde_json::json!({
            "id": "c1",
            "object": "chat.completion.chunk",
            "model": "stub-1",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}],
        });
        if stream.write_all(frame(chunk).as_bytes()).is_err() {
            return;
        }
        std::thread::sleep(gap);
    }
    let finish = serde_json::json!({
        "id": "c1",
        "object": "chat.completion.chunk",
        "model": "stub-1",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
    });
    let usage = serde_json::json!({
        "id": "c1",
        "object": "chat.completion.chunk",
        "model": "stub-1",
        "choices": [],
        "usage": {"prompt_tokens": 10, "completion_tokens": 100, "total_tokens": 110},
    });
    let tail = format!("{}{}data: [DONE]\n\n", frame(finish), frame(usage));
    let _ = stream.write_all(tail.as_bytes());
}

/// Adds the stub as a provider row and makes it the default and `smol` model, so no bench row
/// calls a real provider.
fn point_at_stub(dir: &Path, port: u16) -> anyhow::Result<()> {
    let mut models = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("models.toml"))?;
    write!(
        models,
        "\n[[models]]\nid = \"stub-1\"\nname = \"Bench stub\"\nprovider = \"{STUB_PROVIDER}\"\napi = \"openai-completions\"\nbaseUrl = \"http://127.0.0.1:{port}/v1\"\nreasoning = false\ninput = [\"text\"]\ncontextWindow = 200000\nmaxTokens = 4096\ncredentialCommand = [\"printf\", \"k\"]\n\n[models.cost]\ninput = 0\noutput = 0\n"
    )?;
    let settings = dir.join("settings.toml");
    let mut table: toml::Table = if settings.is_file() {
        fs::read_to_string(&settings)?
            .parse()
            .context("parse the copied settings.toml")?
    } else {
        toml::Table::new()
    };
    table.insert(
        "defaultModel".to_owned(),
        toml::Value::String(STUB_MODEL.to_owned()),
    );
    let roles = table
        .entry("modelRoles")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .context("modelRoles is not a table")?;
    roles.insert(
        "smol".to_owned(),
        toml::Value::String(STUB_MODEL.to_owned()),
    );
    fs::write(&settings, toml::to_string(&table)?)?;
    Ok(())
}

/// Reads the pty until `needle` appears after byte `from`, returning the wall time it took. A `from`
/// of 0 with an empty needle stops at the first byte the chat draws.
fn read_until(
    master: &mut std::fs::File,
    buf: &mut Vec<u8>,
    from: usize,
    needle: &[u8],
    limit: Duration,
) -> anyhow::Result<Option<f64>> {
    let start = Instant::now();
    let mut chunk = [0u8; 32768];
    loop {
        let window = &buf[from..];
        let tail = &window[window.len().saturating_sub(65536)..];
        if contains(&printable(tail), needle) {
            return Ok(Some(ms(start.elapsed())));
        }
        if start.elapsed() >= limit {
            return Ok(None);
        }
        let mut pfd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        if unsafe { libc::poll(&raw mut pfd, 1, 20) } <= 0 {
            continue;
        }
        let read = master.read(&mut chunk).context("read the pty")?;
        if read == 0 {
            return Ok(None);
        }
        let fresh = buf.len();
        buf.extend_from_slice(&chunk[..read]);
        answer_queries(buf, fresh, master)?;
    }
}

/// The lifted sidebar column's first draw, which lands on the frame after a pick, against a
/// warm one on the same terminal. The warm-up is process-wide, so it is one sample per bench run.
fn sidebar_row(ctx: &Ctx) -> Row {
    // The strip and the body come from the published catalog; without one the first draw paints nothing.
    // The column is the classic one, as `--tab` publishes it (frank-chat tab_mode).
    let classic = frank_chat_state::state::Sidebar::default();
    let tabs = classic.registry().column().iter().filter_map(|tab| {
        let std::borrow::Cow::Borrowed(id) = tab.id else { return None };
        // Every classic column tab draws its own body.
        let face = frank_sidebar::ColumnFace::Native;
        Some(frank_sidebar::ColumnTab { id, label: tab.label.clone(), short: tab.label.clone(), face })
    });
    frank_sidebar::set_column_tabs(tabs.collect(), &[], Vec::new());
    let mut terminal = Terminal::new(TestBackend::new(SIDEBAR_WIDTH, TUI_ROWS))
        .unwrap_or_else(|never| match never {});
    let mut paint = || -> f64 {
        let start = Instant::now();
        if terminal
            .draw(|frame| {
                frank_sidebar::draw(
                    frame,
                    ratatui::layout::Rect::new(0, 0, SIDEBAR_WIDTH, TUI_ROWS),
                    None,
                    &[],
                );
            })
            .is_err()
        {
            return f64::NAN;
        }
        ms(start.elapsed())
    };
    let cold = paint();
    let warm: Vec<f64> = (0..ctx.runs.max(1)).map(|_| paint()).collect();
    let mut row = Row::from_samples(Part::Tui, "attach: sidebar first draw", Unit::Ms, warm, "");
    row.limiter = format!(
        "the first draw of the lifted column against {:.1} ms warm on the same terminal: it paints the whole column with no warm state, and it runs inside the same frame as the history",
        row.value
    );
    row.min = cold.min(row.min);
    row.max = cold.max(row.max);
    row
}
