//! `frank lane`: parses the verb and runs it through frank-lane-commands. This binary supplies the
//! chat's reads (the cost look, the transcript render and the archived render) as the `ChatView` seam.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;

use anyhow::bail;
use clap::Parser;
use frank_archive::session_archive::SessionRow;
use frank_chat_state::look_map;
use frank_chat_state::prefs::ChatPrefs;
use frank_chat_state::state::ChatState;
use frank_config::app::FooterConfig;
use frank_config::text::FooterText;
use frank_lane_commands::chat_view::ChatView;
use frank_lane_commands::experiment_report;
use frank_lane_commands::lane_cmd::{self, BoardVerb};
use frank_lane_commands::lane_forget;
use frank_lane_commands::lane_move;
use frank_lane_commands::lane_services;
use frank_rpc::window::round_at_ms;
use frank_runtime::runtime::setup::Setup;
use frank_session::session::SessionManager;
use frank_tui_chat::chat::{FooterLook, Look};
use frank_tui_chat::chat::transcript::entry_lines;
use frank_types::ThinkingLevel;

use crate::args::ExperimentCmd;
use crate::lane_args::{self, LaneArgs};

/// `frank lane` with its own trust flags, which the top-level parser takes before a subcommand.
#[derive(Debug, Parser)]
#[command(name = "frank lane", disable_version_flag = true)]
struct LaneCli {
    /// Trust this project: read its `settings.toml`, `SYSTEM.md`, `APPEND_SYSTEM.md`, `mcp.json`,
    /// `skills` and `prompts` folders.
    #[arg(short = 'a', long, global = true, conflicts_with = "no_approve")]
    approve: bool,
    /// Do not trust this project: ignore its `settings.toml`, `SYSTEM.md`, `APPEND_SYSTEM.md`,
    /// `mcp.json`, `skills` and `prompts` folders.
    #[arg(long, global = true)]
    no_approve: bool,
    #[command(flatten)]
    lane: LaneArgs,
}

/// The chat's reads, supplied by this binary.
struct CliChat;

impl ChatView for CliChat {
    /// The footer look with only the cost rule set: the decimals and the prefix `usd_text` draws a
    /// charge with, from `[chat.footer]` and the footer text. Same as the old `look_map::cost_look`.
    fn cost_look(&self, setup: &Setup) -> FooterLook {
        let config: &FooterConfig = &setup.app.chat.footer;
        let text: &FooterText = &setup.app.text_table.tui.footer;
        FooterLook {
            cost_small_below_cents: config.cost_small_below_cents,
            cost_small_decimals: config.cost_small_decimals,
            cost_decimals: config.cost_decimals,
            cost_prefix: text.cost_prefix.clone(),
            ..FooterLook::default()
        }
    }

    fn table_width(&self) -> Option<usize> {
        if !std::io::stdout().is_terminal() {
            return None;
        }
        ratatui::crossterm::terminal::size()
            .ok()
            .map(|(columns, _)| usize::from(columns))
    }

    fn transcript(
        &self,
        trust_override: Option<bool>,
        session: &SessionManager,
        transcript: &Path,
    ) -> anyhow::Result<String> {
        render_transcript(trust_override, session, transcript)
    }

    fn archived(&self, trust_override: Option<bool>, rows: &[SessionRow]) -> anyhow::Result<String> {
        render_archived(trust_override, rows)
    }
}

/// The chat's look and an empty chat state with the theme's texts set, for this run's settings: where both
/// transcript draws start.
fn chat_start(trust_override: Option<bool>) -> anyhow::Result<(Setup, ChatPrefs, Look, ChatState)> {
    let setup = Setup::load(trust_override)?;
    let (prefs, _) = ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &setup.agent_dir,
        setup.run_off.themes,
    )?;
    let (look, theme) = look_map::look_resolved(&prefs, &setup.app.text_table, &setup.agent_dir)?;
    let mut state = ChatState::new(
        prefs.timestamp_zone,
        String::new(),
        prefs.scroll_page_overlap_rows,
        String::new(),
    );
    state.set_texts(theme);
    Ok((setup, prefs, look, state))
}

/// The lane's session drawn as the chat draws it, one line per rendered row.
fn render_transcript(
    trust_override: Option<bool>,
    session: &SessionManager,
    transcript: &Path,
) -> anyhow::Result<String> {
    let (setup, _, look, mut state) = chat_start(trust_override)?;
    if let Some(change) = session.last_model_change() {
        state.set_model(&change.provider, &change.model_id, None, false, ThinkingLevel::Off);
    }
    let context = session.build_session_context(Some(setup.app.tools.max_bytes))?;
    // The context starts at the newest compaction, which may sit inside a round.
    let round = session.round_open_at(round_at_ms(&context.messages))?;
    state.replace_history_with_floor(&context.messages, None, 0, None, round);
    let lines = drawn_lines(&setup, &look, &state);
    if lines.is_empty() {
        bail!("{} holds no messages yet", transcript.display());
    }
    Ok(lines.join("\n"))
}

/// The lane's archived messages drawn as the chat draws them, one line per rendered row.
fn render_archived(trust_override: Option<bool>, rows: &[SessionRow]) -> anyhow::Result<String> {
    let (setup, prefs, look, mut state) = chat_start(trust_override)?;
    let entries = ChatState::archive_entries(prefs.timestamp_zone, state.texts(), rows);
    state.entries.extend(entries);
    Ok(drawn_lines(&setup, &look, &state).join("\n"))
}

/// The chat state's rows drawn with `look`, one line per rendered row, trailing spaces cut.
fn drawn_lines(setup: &Setup, look: &Look, state: &ChatState) -> Vec<String> {
    let width = ratatui::crossterm::terminal::size()
        .map_or(setup.app.chat.transcript_width, |(columns, _)| columns);
    entry_lines(
        &state.entries,
        look,
        state.expanded_thinking,
        state.expanded_bodies,
        width,
    )
    .iter()
    .map(|line| {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
            .trim_end()
            .to_owned()
    })
    .collect()
}

/// Runs `frank lane` with the arguments after the word `lane`, and returns its exit code.
pub(crate) async fn run(argv: &[OsString]) -> ExitCode {
    let cli = LaneCli::parse_from(std::iter::once(OsString::from("frank lane")).chain(argv.iter().cloned()));
    let trust_override = match (cli.approve, cli.no_approve) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    run_lane(&cli.lane, trust_override).await
}

pub(crate) async fn run_lane(lane: &LaneArgs, trust_override: Option<bool>) -> ExitCode {
    let chat = CliChat;
    match &lane.cmd {
        lane_args::LaneCmd::List {
            json,
            state,
            seat,
            project,
            limit,
            offset,
        } => {
            lane_cmd::list(
                trust_override,
                &chat,
                *json,
                state.as_deref(),
                seat.as_deref(),
                project.clone(),
                *limit,
                *offset,
            )
            .await
        }
        lane_args::LaneCmd::Show {
            lane,
            report,
            json,
            limit,
            offset,
        } => lane_cmd::show(trust_override, &chat, lane, *report, *json, *limit, *offset).await,
        lane_args::LaneCmd::Check {
            lane,
            strict,
            words,
        } => lane_cmd::check(trust_override, lane, *strict, *words).await,
        lane_args::LaneCmd::Board(board) => run_board(board, trust_override).await,
        lane_args::LaneCmd::Cancel { lane, json } => {
            lane_cmd::cancel(trust_override, lane, *json).await
        }
        lane_args::LaneCmd::Services { stop, json } => {
            lane_services::services(trust_override, stop.as_deref(), *json).await
        }
        lane_args::LaneCmd::Forget { lane, json } => {
            lane_forget::forget(trust_override, lane, *json).await
        }
        lane_args::LaneCmd::Move {
            lane,
            machine,
            json,
        } => lane_move::move_lane(trust_override, lane, machine, *json).await,
        lane_args::LaneCmd::Budget { lane, caps, json } => {
            lane_cmd::budget(trust_override, lane, caps, *json).await
        }
        lane_args::LaneCmd::Spawn(args) => lane_cmd::spawn(trust_override, &args.opts()).await,
        lane_args::LaneCmd::Send { lane, text, json } => {
            lane_cmd::send(trust_override, lane, &text.join(" "), *json).await
        }
        lane_args::LaneCmd::Wait {
            lanes,
            timeout,
            json,
        } => lane_cmd::wait(trust_override, lanes, *timeout, *json).await,
        lane_args::LaneCmd::Revive {
            lane,
            text,
            batch,
            json,
            require_worktree,
            model,
            effort,
        } => match (lane, text, batch) {
            (_, _, Some(text)) => lane_cmd::revive_batch(trust_override, text, *json).await,
            (Some(lane), Some(words), None) => {
                let text = words.join(" ");
                lane_cmd::revive(
                    trust_override,
                    lane,
                    &text,
                    *json,
                    *require_worktree,
                    model.as_deref(),
                    *effort,
                )
                .await
            }
            (_, _, None) => {
                eprintln!("frank: lane revive needs LANE and TEXT, or --batch TEXT");
                ExitCode::from(2)
            }
        },
        lane_args::LaneCmd::Model {
            lane,
            model,
            effort,
            json,
        } => lane_cmd::model(trust_override, lane, model, *effort, *json).await,
        lane_args::LaneCmd::Fetch { lane, json } => {
            lane_cmd::fetch(trust_override, lane, *json).await
        }
    }
}

pub(crate) async fn run_board(
    board: &lane_args::BoardArgs,
    trust_override: Option<bool>,
) -> ExitCode {
    match &board.cmd {
        None => lane_cmd::board(trust_override, board.json).await,
        Some(cmd) => {
            let (target, verb) = board_verb(cmd);
            lane_cmd::board_call(
                trust_override,
                target.parent.as_deref(),
                target.lane.as_deref(),
                verb,
                board.json,
            )
            .await
        }
    }
}

/// `frank experiment`: here for the cost look `frank lane list` prints with.
pub(crate) async fn run_experiment(cmd: &ExperimentCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        ExperimentCmd::Report { name, json } => {
            experiment_report::report(trust_override, &CliChat, name.as_deref(), *json).await
        }
    }
}

fn board_verb(cmd: &lane_args::BoardCmd) -> (&lane_args::BoardTarget, BoardVerb) {
    match cmd {
        lane_args::BoardCmd::Add {
            title,
            deps,
            write_scope,
            target,
        } => (
            target,
            BoardVerb::Add {
                title: title.clone(),
                deps: deps.clone(),
                write_scope: write_scope.clone(),
            },
        ),
        lane_args::BoardCmd::Claim { id, target } => (target, BoardVerb::Claim { id: id.clone() }),
        lane_args::BoardCmd::Update {
            id,
            action,
            title,
            write_scope,
            deps,
            target,
        } => (
            target,
            BoardVerb::Update {
                id: id.clone(),
                action: action.clone(),
                title: title.clone(),
                write_scope: write_scope.clone(),
                deps: deps.clone(),
            },
        ),
    }
}
