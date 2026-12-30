//! Bench slice: sessions, TUI and model calls.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, ensure};
use frank_runtime::runtime::setup::Setup;
use frank_session::session::SessionManager;
use frank_session::session::compaction;
use frank_tui::fx::FxAnchors;
use frank_tui::scroll::ScrollView;
use frank_tui_chat::chat::model::{CardBody, ToolCard, ToolStatus};
use frank_tui_chat::chat::{
    ChatScreen, ContextCounts, Entry, FooterData, Look, MAIN_VIEW, PendingRows, draw, transcript,
};
use frank_types::{
    AssistantContent, AssistantMessage, JsonObject, Message, StopReason, TextContent, ToolCall,
    ToolResultMessage, Usage, UserContent, UserMessage, UserMessageContent,
};
use ratatui::{Terminal, backend::TestBackend};

use super::{Ctx, Part, Row, Unit, ms};
use self::sessions_moved::{provider_rows, tui_rows};

#[path = "sessions_moved.rs"]
mod sessions_moved;

const PERSIST_APPENDS: usize = 20;
const RESUME_SIZES: [usize; 2] = [1_000, 10_000];
const SEARCH_SESSIONS: usize = 20;
const SEARCH_ENTRIES: usize = 500;
const SEARCH_NEEDLE: &str = "zebrafish-needle-7731";
const TUI_SIZES: [usize; 3] = [50, 500, 5_000];
const TUI_COLS: u16 = 160;
const TUI_ROWS: u16 = 50;
const WARM_SAMPLES: usize = 20;
const SESSION_AGE: Duration = Duration::from_secs(3600);

pub fn measure(ctx: &Ctx) -> Vec<Row> {
    let work = ctx.scratch.join("sessions-bench");
    let setup = Setup::load(None).map_err(|error| format!("{error:#}"));
    let mut rows = Vec::new();
    rows.extend(sessions(ctx, &work, setup.as_ref().ok()));
    rows.extend(tui(ctx, setup.as_ref().ok()));
    rows.extend(model_calls(ctx, setup.as_ref().ok()));
    rows
}

fn fail(part: Part, names: &[&str], error: &anyhow::Error) -> Vec<Row> {
    names
        .iter()
        .map(|name| Row::skipped(part, *name, format!("{error:#}")))
        .collect()
}

fn no_setup(part: Part, names: &[&str]) -> Vec<Row> {
    names
        .iter()
        .map(|name| {
            Row::skipped(
                part,
                *name,
                "Setup::load failed, so settings are unavailable",
            )
        })
        .collect()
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

fn timed<T>(work: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let value = work();
    (value, ms(start.elapsed()))
}

fn text_of(index: usize) -> String {
    format!(
        "step {index}: inspect crates/frank-{}/src/mod_{index}.rs and explain why handler {index} returns early when the queue is empty. The retry path logs a warning, then the supervisor restarts the worker after a short backoff.",
        index % 17
    )
}

fn text_block(text: String) -> Vec<AssistantContent> {
    vec![AssistantContent::Text(TextContent { text })]
}

/// A conversation shaped like a real session: user turns, assistant replies, and a tool call with
/// its result every fourth step. `needle_at` plants one searchable token.
fn conversation(count: usize, needle_at: Option<usize>) -> Vec<Message> {
    (0..count)
        .map(|index| {
            let mut text = text_of(index);
            if needle_at == Some(index) {
                text.push(' ');
                text.push_str(SEARCH_NEEDLE);
            }
            let timestamp = 1_700_000_000_000 + index as u64;
            match index % 4 {
                0 => Message::User(UserMessage {
                    content: UserMessageContent::Text(text),
                    timestamp,
                }),
                1 => Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContent::Text(TextContent { text }),
                        AssistantContent::ToolCall(Box::new(ToolCall {
                            id: format!("call-{index}"),
                            name: "read".to_owned(),
                            arguments: JsonObject::from_iter([(
                                "path".to_owned(),
                                format!("crates/frank-{}/src/mod_{index}.rs", index % 17).into(),
                            )]),
                            arguments_error: None,
                            thought_signature: None,
                        })),
                    ],
                    ..assistant(timestamp)
                }),
                2 => Message::ToolResult(ToolResultMessage {
                    tool_call_id: format!("call-{}", index - 1),
                    tool_name: "read".to_owned(),
                    content: vec![UserContent::Text(TextContent { text })],
                    details: None,
                    is_error: false,
                    timestamp,
                    duration_ms: None,
                }),
                _ => Message::Assistant(AssistantMessage {
                    content: text_block(text),
                    ..assistant(timestamp)
                }),
            }
        })
        .collect()
}

fn assistant(timestamp: u64) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: "bench".to_owned(),
        provider: "bench".to_owned(),
        model: "bench".to_owned(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp,
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}

/// A session file of `count` messages in `dir`, written by the app's own serializer. The messages
/// are journalled in memory and the app's fork copy writes the file in one pass, because the
/// per-entry writer syncs after every line and generating 10k entries that way would take minutes.
pub(super) fn journal(
    dir: &Path,
    staging: &Path,
    count: usize,
    needle_at: Option<usize>,
) -> anyhow::Result<PathBuf> {
    let mut memory = SessionManager::in_memory();
    for message in conversation(count, needle_at) {
        memory.append_message(message)?;
    }
    fs::create_dir_all(staging)?;
    let source = staging.join(format!("source-{count}.jsonl"));
    fs::write(&source, memory.branch_jsonl()?)?;
    let forked = SessionManager::fork_from(&source, dir)?;
    fs::remove_file(&source)?;
    forked
        .path()
        .map(Path::to_path_buf)
        .context("forked session has no file")
}

fn age(path: &Path) -> anyhow::Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now() - SESSION_AGE)?;
    Ok(())
}

fn sessions(ctx: &Ctx, work: &Path, setup: Option<&Setup>) -> Vec<Row> {
    let mut rows = Vec::new();
    match persist(ctx, work) {
        Ok(row) => rows.push(row),
        Err(error) => rows.extend(fail(Part::Sessions, &["persist one entry"], &error)),
    }
    match resume(ctx, work) {
        Ok(found) => rows.extend(found),
        Err(error) => rows.extend(fail(
            Part::Sessions,
            &["resume 1000 entries", "resume 10000 entries"],
            &error,
        )),
    }
    match setup {
        Some(setup) => match compact(ctx, work, setup) {
            Ok(found) => rows.extend(found),
            Err(error) => rows.extend(fail(
                Part::Sessions,
                &["compaction 1000 entries", "compaction 10000 entries"],
                &error,
            )),
        },
        None => rows.extend(no_setup(
            Part::Sessions,
            &["compaction 1000 entries", "compaction 10000 entries"],
        )),
    }
    rows.push(Row::skipped(
        Part::Sessions,
        "compaction with model summary",
        "the summary is one model call; its time is the provider's, listed under model calls, and the bench spends no tokens",
    ));
    match search(ctx, work) {
        Ok(found) => rows.extend(found),
        Err(error) => rows.extend(fail(
            Part::Sessions,
            &["transcript search cold index", "transcript search warm"],
            &error,
        )),
    }
    rows
}

fn persist(ctx: &Ctx, work: &Path) -> anyhow::Result<Row> {
    let dir = work.join("persist");
    fs::create_dir_all(&dir)?;
    let mut samples = Vec::with_capacity(ctx.runs);
    let mut line_bytes = 0u64;
    for _ in 0..ctx.runs {
        let mut session = SessionManager::create(&dir);
        let mut messages = conversation(PERSIST_APPENDS + 1, None).into_iter();
        session.append_message(messages.next().context("no message")?)?;
        let path = session.path().context("session has no file")?.to_owned();
        let mut each = Vec::with_capacity(PERSIST_APPENDS);
        for message in messages {
            let before = fs::metadata(&path)?.len();
            let (result, elapsed) = timed(|| session.append_message(message));
            result?;
            line_bytes = fs::metadata(&path)?.len() - before;
            each.push(elapsed);
        }
        samples.push(median(&each));
    }
    let baseline = bare_append(&dir.join("baseline.jsonl"), line_bytes, PERSIST_APPENDS)?;
    let value = median(&samples);
    Ok(Row::from_samples(
        Part::Sessions,
        "persist one entry",
        Unit::Ms,
        samples,
        format!(
            "disk sync: a bare {line_bytes}-byte append + sync_all in the same directory takes {baseline:.2} ms, {:.0}% of the {value:.2} ms entry write",
            baseline / value * 100.0
        ),
    ))
}

fn bare_append(path: &Path, bytes: u64, count: usize) -> anyhow::Result<f64> {
    let line = vec![b'x'; usize::try_from(bytes)?];
    let mut each = Vec::with_capacity(count);
    for _ in 0..count {
        let (result, elapsed) = timed(|| -> std::io::Result<()> {
            let mut file = OpenOptions::new().create(true).append(true).open(path)?;
            file.write_all(&line)?;
            file.sync_all()
        });
        result?;
        each.push(elapsed);
    }
    Ok(median(&each))
}

fn resume(ctx: &Ctx, work: &Path) -> anyhow::Result<Vec<Row>> {
    let staging = work.join("staging");
    let mut rows = Vec::new();
    for count in RESUME_SIZES {
        let dir = work.join(format!("resume-{count}"));
        let path = journal(&dir, &staging, count, None)?;
        let bytes = fs::metadata(&path)?.len();
        let mut samples = Vec::with_capacity(ctx.runs);
        let mut opens = Vec::with_capacity(ctx.runs);
        let mut reads = Vec::with_capacity(ctx.runs);
        for _ in 0..ctx.runs {
            let (bytes_read, read_ms) = timed(|| fs::read(&path));
            bytes_read?;
            let (opened, open_ms) = timed(|| SessionManager::open(&path));
            let session = opened?;
            let (context, context_ms) = timed(|| session.build_session_context(None));
            let context = context?;
            ensure!(
                !context.messages.is_empty(),
                "resumed session has no messages"
            );
            reads.push(read_ms);
            opens.push(open_ms);
            samples.push(open_ms + context_ms);
        }
        let (open, read, total) = (median(&opens), median(&reads), median(&samples));
        rows.push(Row::from_samples(
            Part::Sessions,
            format!("resume {count} entries"),
            Unit::Ms,
            samples,
            format!(
                "journal parse: opening the {:.1} MiB file takes {open:.1} of {total:.1} ms, and a bare read of the same bytes {read:.1} ms",
                bytes as f64 / 1_048_576.0
            ),
        ));
    }
    Ok(rows)
}

fn compact(ctx: &Ctx, work: &Path, setup: &Setup) -> anyhow::Result<Vec<Row>> {
    let settings = setup
        .loaded
        .settings
        .get::<frank_settings::session::CompactionSettings>();
    let limits = &setup.app.compaction;
    let max_chars = usize::try_from(
        settings.reserve_tokens * limits.summary_budget_permille / 1000 * limits.chars_per_token,
    )?;
    let mut rows = Vec::new();
    for count in RESUME_SIZES {
        let name = format!("compaction {count} entries");
        let source = fs::read_dir(work.join(format!("resume-{count}")))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .context("resume journal is missing")?;
        let copies = work.join(format!("compact-{count}"));
        fs::create_dir_all(&copies)?;
        let (mut totals, mut prepares, mut renders, mut appends) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut summarised = 0;
        for run in 0..ctx.runs {
            let copy = copies.join(format!("run-{run}.jsonl"));
            fs::copy(&source, &copy)?;
            let mut session = SessionManager::open(&copy)?;
            let (prepared, prepare_ms) = timed(|| -> anyhow::Result<_> {
                let owned = session.compaction_branch()?;
                let branch: Vec<_> = owned.iter().map(AsRef::as_ref).collect();
                Ok(compaction::prepare(&branch, settings, limits, true, None))
            });
            let Some(prepared) = prepared? else {
                rows.push(Row::skipped(
                    Part::Sessions,
                    name.clone(),
                    "compaction::prepare found nothing to summarise at the configured keepRecentTokens",
                ));
                break;
            };
            summarised = prepared.to_summarize.len();
            let (summary, render_ms) = timed(|| {
                compaction::extractive_summary(&prepared.to_summarize, max_chars, settings)
            });
            let (appended, append_ms) = timed(|| {
                session.append_compaction(
                    &summary,
                    Some(&prepared.first_kept_entry_id),
                    prepared.tokens_before,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            });
            appended?;
            prepares.push(prepare_ms);
            renders.push(render_ms);
            appends.push(append_ms);
            totals.push(prepare_ms + render_ms + append_ms);
        }
        if totals.is_empty() {
            continue;
        }
        let total = median(&totals);
        let parts = [
            ("branch walk, token estimate and cut", median(&prepares)),
            ("extractive summary render", median(&renders)),
            ("synced compaction entry append", median(&appends)),
        ];
        let (bound, bound_ms) = parts
            .iter()
            .copied()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or(("", 0.0));
        rows.push(Row::from_samples(
            Part::Sessions,
            name,
            Unit::Ms,
            totals,
            format!(
                "{bound}: {bound_ms:.1} of {total:.1} ms (prepare {:.1}, render {:.1}, append {:.1}); extractive path over {summarised} messages, no model call",
                parts[0].1, parts[1].1, parts[2].1
            ),
        ));
    }
    Ok(rows)
}

fn search(ctx: &Ctx, work: &Path) -> anyhow::Result<Vec<Row>> {
    let root = work.join("search-sessions");
    let staging = work.join("staging");
    let agent = work.join("search-agent");
    fs::create_dir_all(&agent)?;
    let mut total_bytes = 0;
    for session in 0..SEARCH_SESSIONS {
        let needle_at = (session == SEARCH_SESSIONS / 2).then_some(SEARCH_ENTRIES / 2);
        let path = journal(&root, &staging, SEARCH_ENTRIES, needle_at)?;
        total_bytes += fs::metadata(&path)?.len();
        age(&path)?;
    }
    let index_files = ["metrics.sqlite", "metrics.sqlite-wal", "metrics.sqlite-shm"];
    let mut cold = Vec::with_capacity(ctx.runs);
    for _ in 0..ctx.runs {
        for file in index_files {
            let _ = fs::remove_file(agent.join(file));
        }
        cold.push(run_search(ctx, &agent, &root)?);
    }
    let warm: Vec<f64> = (0..ctx.runs)
        .map(|_| run_search(ctx, &agent, &root))
        .collect::<anyhow::Result<_>>()?;
    let baseline = ctx.sample_frank(&["--version"])?;
    let (cold_ms, warm_ms, spawn_ms) = (median(&cold), median(&warm), median(&baseline));
    let entries = SEARCH_SESSIONS * SEARCH_ENTRIES;
    let mib = total_bytes as f64 / 1_048_576.0;
    Ok(vec![
        Row::from_samples(
            Part::Sessions,
            "transcript search cold index",
            Unit::Ms,
            cold,
            format!(
                "sqlite FTS5 index build over {entries} entries ({mib:.1} MiB, {SEARCH_SESSIONS} files): the same query with the index already built takes {warm_ms:.0} ms, so {:.0}% is the build",
                (cold_ms - warm_ms) / cold_ms * 100.0
            ),
        ),
        Row::from_samples(
            Part::Sessions,
            "transcript search warm",
            Unit::Ms,
            warm,
            format!(
                "process spawn: `frank --version` alone takes {spawn_ms:.0} ms of this {warm_ms:.0} ms (index checkpoint check of {SEARCH_SESSIONS} files plus the FTS query is the rest)"
            ),
        ),
    ])
}

fn run_search(ctx: &Ctx, agent: &Path, root: &Path) -> anyhow::Result<f64> {
    let start = Instant::now();
    let output = Command::new(&ctx.binary)
        .args(["sessions", "search", "--transcripts", "--session-dir"])
        .arg(root)
        .arg(SEARCH_NEEDLE)
        .env("FRANK_CODING_AGENT_DIR", agent)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    let elapsed = ms(start.elapsed());
    ensure!(
        output.status.success(),
        "frank sessions search --transcripts exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ensure!(
        String::from_utf8_lossy(&output.stdout).contains(SEARCH_NEEDLE),
        "frank sessions search --transcripts did not find the planted needle"
    );
    Ok(elapsed)
}

fn tui_entries(count: usize) -> Vec<Entry> {
    (0..count)
        .map(|index| match index % 6 {
            0 => Entry::User {
                harness: false,
                text: text_of(index),
                time: "12:00:00".to_owned(),
                images: Vec::new(),
            },
            1 | 4 => Entry::Assistant {
                text: format!(
                    "## Finding {index}\n\nThe handler in `mod_{index}.rs` returns early when the queue is empty. Steps:\n\n- check the **backoff** before the restart\n- log the retry with the worker id\n- keep the *last* error for the report\n\n```rust\nfn handler(queue: &Queue) -> Option<Job> {{\n    queue.pop().or_else(|| retry(queue))\n}}\n```\n\nSee [the notes](https://example.com/{index}) for the longer write-up."
                ),
                streaming: false,
                time: Some("12:00:03".to_owned()),
                interrupted: false,
            },
            2 => Entry::Tool(ToolCard {
                started: None,
                id: format!("call-{index}"),
                name: "read".to_owned(),
                args: format!("path: crates/frank-{}/src/mod_{index}.rs", index % 17),
                status: ToolStatus::Ok,
                note: String::new(),
                body: CardBody::Text(
                    (0..12)
                        .map(|line| format!("{line:>4}  let value_{line} = compute({index}, {line});"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
            }),
            3 => Entry::Thinking {
                text: format!("Considering whether handler {index} should retry before it gives up."),
                streaming: false,
                seconds: None,
                cut: false,
                tokens: None,
            },
            _ => Entry::Notice(format!("Compacted {index} messages")),
        })
        .collect()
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
        profile: None,
        child: None,
        vim_label: None,
    }
}

struct TuiSample {
    count: usize,
    cold: Vec<f64>,
    warm: Vec<f64>,
    incremental: Vec<f64>,
}

fn tui(ctx: &Ctx, setup: Option<&Setup>) -> Vec<Row> {
    let mut rows = Vec::new();
    let names = [
        "frame build cold",
        "frame draw warm",
        "frame draw one new entry",
    ];
    match setup {
        Some(setup) => match tui_samples(ctx, setup) {
            Ok(found) => rows.extend(tui_rows(&found)),
            Err(error) => rows.extend(fail(Part::Tui, &names, &error)),
        },
        None => rows.extend(no_setup(Part::Tui, &names)),
    }
    rows.push(Row::skipped(
        Part::Tui,
        "wheel latency",
        "needs the chat TUI in a live pty with a screen emulator (scrollbench.py drives pyte from /tmp/frank-pots/venv); an in-process bench cannot own a terminal",
    ));
    rows.push(Row::skipped(
        Part::Tui,
        "streaming cpu",
        "needs a live pty and a model reply to stream (streambench.py sends a real prompt); the bench spends no tokens",
    ));
    rows
}

fn tui_samples(ctx: &Ctx, setup: &Setup) -> anyhow::Result<Vec<TuiSample>> {
    let prefs = frank_chat_state::prefs::ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &ctx.scratch,
        setup.run_off.themes,
    )?
    .0;
    let (look, _): (Look, _) =
        frank_chat_state::look_map::look_resolved(&prefs, &setup.app.text_table, &ctx.scratch)?;
    let mut terminal = Terminal::new(TestBackend::new(TUI_COLS, TUI_ROWS))?;
    let input: [String; 0] = [];
    let mut found = Vec::new();
    for count in TUI_SIZES {
        let mut entries = tui_entries(count);
        let scroll = ScrollView::new(4);
        let cold = (0..ctx.runs)
            .map(|run| {
                let width = 90 + u16::from(run % 2 == 0);
                let start = Instant::now();
                std::hint::black_box(transcript::window(
                    MAIN_VIEW,
                    &entries,
                    &[],
                    &[],
                    &look,
                    false,
                    false,
                    width,
                    &scroll,
                    usize::from(TUI_ROWS) - 6,
                    None,
                    None,
                ));
                ms(start.elapsed())
            })
            .collect();
        let input_scroll = Cell::new(0);
        let mut paint = |entries: &[Entry]| -> anyhow::Result<f64> {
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
                fx: FxAnchors::default(),
                selection: None,
            };
            let start = Instant::now();
            terminal.draw(|frame| {
                draw(frame, &screen, &look, "", "", "");
            })?;
            Ok(ms(start.elapsed()))
        };
        paint(&entries)?;
        let warm = (0..WARM_SAMPLES)
            .map(|_| paint(&entries))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut grown = tui_entries(WARM_SAMPLES);
        let incremental = (0..WARM_SAMPLES)
            .map(|_| {
                entries.push(grown.remove(0));
                paint(&entries)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        found.push(TuiSample {
            count,
            cold,
            warm,
            incremental,
        });
    }
    Ok(found)
}

fn model_calls(ctx: &Ctx, setup: Option<&Setup>) -> Vec<Row> {
    const NAMES: [&str; 3] = [
        "time to first token p50",
        "total latency p50",
        "output tok/s",
    ];
    let Some(setup) = setup else {
        return no_setup(Part::ModelCalls, &NAMES);
    };
    match provider_rows(ctx, setup) {
        Ok(rows) if rows.is_empty() => NAMES
            .iter()
            .map(|name| {
                Row::skipped(
                    Part::ModelCalls,
                    *name,
                    "the metrics index holds no successful call yet",
                )
            })
            .collect(),
        Ok(rows) => rows,
        Err(error) => fail(Part::ModelCalls, &NAMES, &error),
    }
}

