mod exit_line;

use exit_line::note_chat_end;
use super::super::cmd_session;
use super::super::commands::{changelog, entries, thinking::ThinkingLevels};
use super::super::fx_map;
use super::super::journal_watch;
use super::super::keymap::{Action, ChatKeys};
use super::super::look_map;
use super::super::look_watch::LookFiles;
use super::super::loop_mode::{ActiveLoop, LoopLimits};
use super::super::prefs::ChatPrefs;
use super::super::prompt_log::{self, PromptLog};
use super::super::quit_confirm::QuitConfirm;
use super::super::refresh;
use super::super::remote::RemoteChat;
use super::super::state::{ChatState, PanelLimits, ScanDone, Sidebar, digest};
use super::Ui;
use super::models_cache::ModelsCache;
use super::popup_keys::file_provider;
use super::restart::{Cause, resumed_notice};
use super::first_start;
use super::starting::{Starting, while_starting};
use super::theme::register_reply_renderer;
use super::trace::start_trace;
use crate::tab_mode::lane_view::LaneSessions;
use crate::tab_mode::probe_background;
use anyhow::Context;
use anyhow::{Result, bail};
use std::io::IsTerminal;
use frank_runtime::runtime::setup::Setup;
use frank_runtime::runtime::{self, SessionFlags};
use frank_chat_remote::daemon_target::StartPhase;
use frank_chat_remote::env::{ChatEnv, ChatRuntime, OpenFlags, OpenOverrides};
use frank_settings::chat::{ChatSettings, TuiMode};
use frank_settings::daemon::DaemonSettings;
use frank_settings::fx::FxPresetsSettings;
use frank_settings::gate::GateSettings;
use frank_settings::panel::PanelDensity;
use frank_settings::safety::ApprovalsSettings;
use frank_settings::{self, ChatDesign, chat::FooterSegment, panel::{PanelAgentsScope, PanelDesign, PanelSettings}};
use frank_tools_lanes::tools::ask::AskRequest;
use frank_rpc::daemon::DaemonPaths;
use frank_theme::chat_theme;
use frank_tui::fx::FxRunner;
use frank_tui::osc::{ProgramStatus, ProgramStatusReporter};
use frank_tui::sink::{self, TtyOut};
use frank_tui::terminal::{self, Restore, Tui, enable_paste, spawn_reader};
use frank_tui::tsp;
use frank_tui::wordmark::Header;
use frank_tui_chat::chat::{HudPlace, IssueShape, Look, PanelMode};
use frank_types::BuildId;
use frank_fmt::text::fill;
use ratatui::crossterm::event::Event;
use serde_json::json;
use std::cell::Cell;
use std::env;
use std::io::Write;
use std::io::{self};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::pin::pin;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Opens `daemon.dir`/`daemon.chatLogFile` and installs the panic hook. A chat that cannot open
/// the file still runs. The terminal is not redirected. A TUI needs it.
fn open_process_log(setup: &Setup, agent_dir: &Path, sha: &str) {
    let settings = setup.global_only.settings.get::<DaemonSettings>();
    let Ok(paths) = DaemonPaths::resolve(&settings.dir, agent_dir) else {
        return;
    };
    let path = paths.dir().join(&settings.chat_log_file);
    if frank_machine::process_log::open(&path, settings.log_max_bytes).is_err() {
        return;
    }
    frank_machine::process_log::install_panic_hook("frank");
    let cwd = env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_else(|_| "-".to_owned());
    let _ = frank_machine::process_log::write_line(&frank_machine::process_log::start_line(
        "frank",
        std::process::id(),
        sha,
        "none",
        &cwd,
    ));
    if env::var("FRANK_FORCE_PANIC").is_ok() {
        panic!("forced panic");
    }
}

/// The project folder the startup wordmark names: `~` for the home folder, `~/<rest>` under it, the
/// full path otherwise.
fn project_label(folder: &Path) -> String {
    // An empty or root HOME has no normal component, so it names no home folder at all.
    if let Some(home) = env::var_os("HOME").as_deref().map(Path::new)
        && home.components().any(|c| matches!(c, Component::Normal(_)))
        && let Ok(rest) = folder.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", rest.display())
        };
    }
    folder.display().to_string()
}

/// The panel log beside `daemon.log`, named by `daemon.panelLogFile`.
fn panel_log_path(setup: &Setup, agent_dir: &Path) -> PathBuf {
    let settings = setup.global_only.settings.get::<DaemonSettings>();
    DaemonPaths::resolve(&settings.dir, agent_dir)
        .map(|paths| paths.dir().join(&settings.panel_log_file))
        .unwrap_or_else(|_| agent_dir.join(&settings.panel_log_file))
}

/// Armed after the log opens. [`note_chat_end`] disarms it, including when a signal will write
/// the reason from `main`. Drop writes a line only when nothing else did.
struct ChatExitGap;

impl ChatExitGap {
    fn arm() -> Self {
        CHAT_EXIT_GAP.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for ChatExitGap {
    fn drop(&mut self) {
        if CHAT_EXIT_GAP.swap(false, std::sync::atomic::Ordering::SeqCst) {
            frank_machine::process_log::note_exit("frank", "error: chat ended without an exit line");
        }
    }
}

/// Uninstalls the warning sink however the chat ends, so a later warning prints to stderr again.
struct WarningSinkGuard;

impl Drop for WarningSinkGuard {
    fn drop(&mut self) {
        runtime::setup::set_warning_sink(None);
    }
}

static CHAT_EXIT_GAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The surface the chat opens.
const SURFACE: &str = "s1";

/// Opens surface `s1` inline. Called from `run_chat` after `start_chat` has entered the terminal with
/// `terminal::start`. A fullscreen chat leaves the alternate screen first, then writes the one `o`
/// frame and sets the latch, so the `o` goes out on the main screen: Tern refuses an inline surface
/// opened on the alternate screen (`inline surfaces need the main screen`, 2026-11-11) and then refuses
/// every frame as an unknown surface. The first `f` frame follows on the first draw (`tsp_parts::emit`).
/// `chat:true` opens a Tern chat session, whose `main` is the transcript and `dock` the composer
/// (https://docs.stencil.so/tern/protocol/surfaces.md, section 'chat').
fn open_native_surface(fullscreen: bool) -> io::Result<()> {
    if fullscreen {
        terminal::leave_alternate_screen()?;
    }
    let mut out = TtyOut::default();
    out.write_all(&tsp::frame(
        "o",
        r#"{"id":"s1","mode":"inline","title":"frank","chat":true}"#,
    ))?;
    out.write_all(&frank_tui_chat::chat::tsp_parts::style())?;
    out.flush()?;
    tsp::set_surface_open(true);
    Ok(())
}

/// Closes surface `s1` with an `x` frame, `keep` true, when it is open. The spike closes with keep true
/// (`crates/frank-tui/examples/tsp_chat.rs`), so the content stays on screen after the chat exits.
pub(in crate::app) fn close_native_surface() -> io::Result<()> {
    if !tsp::surface_open() {
        return Ok(());
    }
    tsp::set_surface_open(false);
    // Once: the restore at quit discards queued frames, and no repaint closes a surface.
    sink::write_once(tsp::frame(
        "x",
        &json!({"id": SURFACE, "keep": true}).to_string(),
    ));
    Ok(())
}

/// The footer row under the column's tabs: the keys that walk the tabs, scroll the body and cycle the
/// mode, each as its first binding is written in settings (`alt+j`, not the macOS `option+j` label).
/// Redesign adds the numbered-tab key first, since its strip is nine numbered tabs.
fn panel_footer(keys: &ChatKeys, design: PanelDesign) -> Vec<String> {
    let key = |action: Action| keys.keys(action).first().cloned().unwrap_or_default();
    let tabs = format!(
        "{} tabs",
        ChatKeys::pair(&key(Action::PanelNextTab), &key(Action::PanelPrevTab))
    );
    let scroll = format!(
        "{} scroll",
        ChatKeys::pair(&key(Action::PanelNextRow), &key(Action::PanelPrevRow))
    );
    let mode = format!("{} mode", key(Action::PanelToggle));
    match design {
        PanelDesign::Classic => vec![tabs, scroll, mode],
        PanelDesign::Redesign => vec!["1-9 tab".to_owned(), tabs, scroll, mode],
    }
}

/// Opens the chat screen and runs it until the user quits, `cancel` fires, or `leaving` says the
/// process is ending. `trust_override` is
/// `--approve` or `--no-approve` and decides whether the project's settings and system-prompt files are read.
/// `early` is the no-echo guard the CLI armed before its own startup work; `None` arms it here.
// The argument list is the caller's flag set; a struct for it would only move the list.
#[allow(clippy::too_many_arguments)]
pub async fn run_chat(
    model: Option<&str>,
    _account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    panel: bool,
    resume: bool,
    build: &BuildId,
    cancel: &CancellationToken,
    leaving: &CancellationToken,
    runtime: Arc<dyn ChatRuntime>,
    early: Option<terminal::EarlyRaw>,
) -> Result<()> {
    // Before any startup work, so a key typed while the config loads is not echoed by the kernel. The
    // guard restores the tty on every failure before the terminal starts.
    let early = match early {
        Some(guard) => guard,
        None => terminal::early_raw()?,
    };
    // Read before the start steps, which can wait on the daemon for seconds: an install that renames
    // a new `frank` over this file in that time leaves `current_exe()` naming the unlinked file on
    // Linux.
    let binary = env::current_exe().map_err(|error| error.to_string());
    // The chat publishes its own session rows. Claimed before anything paints, so the sidebar's
    // disk scan never starts and overwrites them.
    frank_sidebar::session_source::claim_host();
    let app = frank_config::app::load(chat_theme::reject_moved_keys)?;
    let agent_dir = frank_config::app::process_agent_dir(&app)?;
    let setup = Setup::load(trust_override)?;
    open_process_log(&setup, &agent_dir, build.sha);
    // Disarmed by `note_chat_end`. A `?` before that still leaves an exit line, because a start
    // line with no exit reads as a vanished process.
    let _exit_gap = ChatExitGap::arm();
    let started = match Box::pin(start_chat(
        &app,
        &setup,
        &agent_dir,
        model,
        trust_override,
        flags,
        resume,
        build,
        early,
        runtime,
        leaving,
    ))
    .await
    {
        Ok(Some(started)) => started,
        // The person or a signal left the first screen: the chat ends as a normal quit does.
        Ok(None) => {
            note_chat_end(&Ok(()), false, leaving.is_cancelled(), None);
            return Ok(());
        }
        Err(error) => {
            // The start steps failed after the log opened, so the reason goes to chat.log here.
            let result: Result<()> = Err(error);
            note_chat_end(&result, false, leaving.is_cancelled(), None);
            return result;
        }
    };
    let Started {
        prefs,
        look,
        theme,
        cwd,
        git_cwd,
        snapshot_dir,
        terminal,
        restore,
        warning_rx,
        _warning_sink,
        mut keys,
        keyboard_query_timeout,
        key_burst_max_bytes,
        paste_marker_chars,
        native_surface,
        program_status,
        mut hangup,
        trace_at,
        daemon_started,
        mut chat,
        fx,
        first,
    } = started;
    let (ask_tx, asks) = mpsc::unbounded_channel::<AskRequest>();
    let (btw_tx, btw) = mpsc::unbounded_channel::<frank_rpc::protocol::BtwOutcome>();
    let (scan_tx, scan) = mpsc::unbounded_channel::<ScanDone>();
    let (paste_tx, paste) =
        mpsc::unbounded_channel::<Result<crate::state::Clipboard, String>>();
    let (queue_tx, queue) = mpsc::unbounded_channel::<super::super::remote::QueuedMessages>();
    let (build_tx, build_refresh) = mpsc::unbounded_channel::<()>();
    let (look_tx, look_wake) = mpsc::unbounded_channel::<()>();
    chat.set_ask_sink(ask_tx);
    chat.set_btw_sink(btw_tx);
    chat.set_queue_sink(queue_tx);
    chat.set_build_sink(build_tx);
    chat.set_look_sink(look_tx);
    let ext_commands = chat.extension_commands(&entries::names());
    let ext_warnings = chat.take_warnings();
    let resume_hint = theme.resume_hint.clone();
    let reply_kept_hint = theme.reply_kept_hint.clone();
    let reply_kept = Cell::new(false);
    let result: Result<()> = Box::pin(async {
        if flags.overrides.advisor && !chat.advisor_on() {
            chat.set_advisor(true).await?;
        }
        // A replacement started by `/restart` during a reply finds plan or advisor already on in
        // the daemon's session. `set_plan` and `set_advisor` are refused while a turn runs, so each
        // override is sent only when it is off.
        if flags.overrides.plan && !chat.plan_on() {
            chat.set_plan(true).await?;
        }
        let models = chat.available_models()?;
        start_trace("models", trace_at);
        let thinking_levels = ThinkingLevels::new(chat.available_thinking_levels());
        let commands_stamp = chat.mirror_stamp();
        let provider = file_provider(
            entries::specs(
                models,
                thinking_levels.clone(),
                &ext_commands,
                &chat.templates(),
                &chat.skills(),
            ),
            cwd,
            setup.loaded.settings.get::<ChatSettings>(),
            look.theme.select_fd_missing.clone(),
        );
        register_reply_renderer(&look);
        let panel_settings = chat.panel_settings();
        frank_sidebar::set_agents_active_only(panel_settings.agents_active_only);
        frank_sidebar::set_agents_chat_split_enabled(panel_settings.agents_chat_split);
        frank_sidebar::set_agents_wide_cols(panel_settings.wide_cols);
        frank_sidebar::set_agents_meter(panel_settings.agents_meter);
        frank_sidebar::set_agents_live_line(panel_settings.density == PanelDensity::Cozy);
        frank_sidebar::set_key_hint(Some(setup.app.text_table.tui.agents.key_hint.clone()));
        frank_sidebar::set_panel_footer(panel_footer(&prefs.keys, panel_settings.design));
        crate::tab_mode::set_agents_chat_split_hints(&prefs.keys);
        frank_sidebar::lane_detail::set_agent_detail(Box::new(LaneSessions::new(&setup, false)?));
        frank_sidebar::set_agents_playbook_tag(panel_settings.agents_playbook_tag);
        frank_sidebar::set_agents_group_by_playbook(panel_settings.agents_group_by_playbook);
        frank_sidebar::set_agents_scope_all(panel_settings.agents_scope == PanelAgentsScope::All);
        let start_dir = env::current_dir()?;
        frank_sidebar::set_start_dir(start_dir.canonicalize().unwrap_or(start_dir));
        frank_sidebar::set_waiting_secs(panel_settings.waiting_secs);
        frank_sidebar::set_waiting_view(panel_settings.waiting_view);
        frank_sidebar::set_agents_idle_secs(panel_settings.agents_idle_secs);
        frank_sidebar::set_usage_view(
            panel_settings.usage_range.name(),
            panel_settings.usage_graph.name(),
        );
        frank_sidebar::set_inbox_mobile(panel_settings.inbox_mobile);
        let limits = PanelLimits {
            cols: limit(panel_settings.dock_cols),
            hud_cols: limit(panel_settings.hud_cols),
            hud_place: match panel_settings.hud_place {
                frank_settings::panel::PanelHudPlace::Float => HudPlace::Float,
                frank_settings::panel::PanelHudPlace::Right => HudPlace::Right,
                frank_settings::panel::PanelHudPlace::Top => HudPlace::Top,
                frank_settings::panel::PanelHudPlace::Bottom => HudPlace::Bottom,
            },
            issue_shape: match panel_settings.issue_shape {
                frank_settings::panel::PanelIssueShape::Drawer => IssueShape::Drawer,
                frank_settings::panel::PanelIssueShape::Popup => IssueShape::Popup,
            },
            sidechat_strip: panel_settings.sidechat_strip,
            sidechat_glyph: panel_settings.sidechat_glyph.clone(),
            hud_float_wrap: panel_settings.hud_float_wrap,
            hud_show_empty: panel_settings.hud_show_empty,
            waiting_view: panel_settings.waiting_view,
            hud_yields_to_panel: panel_settings.hud_yields_to_panel,
            min_cols: limit(panel_settings.min_cols),
            chat_min_cols: limit(panel_settings.chat_min_cols),
            popup_percent: limit(panel_settings.popup_percent),
            reading_height_percent: limit(panel_settings.reading_height_percent),
            reading_chat_rows: limit(panel_settings.reading_chat_rows),
            preview_bytes: panel_settings.detail_preview_bytes,
            todo_preview_rows: panel_settings.todo_preview_rows,
            lane_rows: panel_settings.lane_rows,
            tree_collapse_threshold: panel_settings.tree_collapse_threshold,
            agent_rows: panel_settings.agent_rows,
            hud_tabs: panel_settings.hud_tabs.clone(),
        };
        let panel_tabs = panel_settings.tabs.clone();
        let panel_tab_groups = panel_settings.tab_groups.clone();
        let is_git = |segment: &FooterSegment| matches!(segment, FooterSegment::Git);
        // The redesign session column's Workspace block draws from the Git watch, so
        // `chat.design = redesign` builds it even when no footer or topbar segment is Git.
        // The git watch, the panel start, the feed, the update watch and the profile are not needed to
        // draw the first frame or accept a key. The Ui starts each one after its first render.
        let git_start = (prefs.segments.iter().any(is_git)
            || (prefs.topbar_enabled && prefs.topbar_segments.iter().any(is_git))
            || setup.loaded.settings.get::<ChatSettings>().design == ChatDesign::Redesign)
        .then(|| {
            (
                git_cwd,
                Duration::from_millis(
                    setup
                        .loaded
                        .settings
                        .get::<ChatSettings>()
                        .git_refresh_ms
                        .max(1),
                ),
            )
        });
        // A side panel is never worth losing the chat. Both outcomes become rows once the probe answers, because the chat already owns the screen.
        let panel_start = (panel || panel_settings.enabled).then(|| {
            (
                panel_settings.listen.clone(),
                panel_log_path(&setup, &agent_dir),
                agent_dir.to_path_buf(),
                Duration::from_millis(panel_settings.probe_timeout_ms),
            )
        });
        let feed_rx = super::feed::slot();
        let reload = chat.binary_reload();
        let mut ui_state = {
            let (reasoning, level) = chat.thinking();
            let model_id = chat.model_id();
            let mut state = ChatState::new(
                prefs.timestamp_zone,
                model_id.clone(),
                prefs.scroll_page_overlap_rows,
                prefs.keys.label(Action::Interrupt),
            );
            state.set_project(
                env::current_dir()
                    .map(|dir| project_label(&dir))
                    .unwrap_or_else(|_| "-".to_owned()),
            );
            state.set_loaded_keep(prefs.transcript_keep_rows);
            // The decisions a turn made are read from the archive the decision backend writes, so the
            // Decisions card shows them beside the rule fires.
            state.set_decisions_archive(setup.sessions_archive_location().path().ok());
            state.expanded_thinking = prefs.expand_thinking;
            state.side.sidechat_focus_key = prefs.keys.label(Action::SidechatFocus);
            state.side.sidechat_log_key = prefs.keys.label(Action::SidechatLog);
            state.set_model(
                &chat.provider(),
                &chat.model_id(),
                chat.context_window(),
                reasoning,
                level,
            );
            state.set_plan(chat.plan_on());
            let fx_config = fx_map::fx_config(&setup.loaded.settings, &theme)?;
            state.set_texts(theme); state.set_redesign(prefs.design == ChatDesign::Redesign);
            state.set_pasted_image_cards(
                prefs
                    .pasted_images
                    .then_some((prefs.pasted_image_max_cols, prefs.pasted_image_max_rows)),
            );
            cmd_session::draw_branch(&chat, &mut state);
            cmd_session::push_open_notices(&chat, &mut state);
            let digest = digest::read_on_open(&mut state, &setup, &agent_dir).await;
            // Under `frank -r` the picked session replaces the transcript (`replace_history`
            // clears every row), so the digest waits until that session has loaded.
            if resume {
                state.pending_digest = Some(digest);
            } else {
                digest.show(&mut state);
            }
            let cycle = panel_settings
                .cycle
                .iter()
                .map(|arm| {
                    PanelMode::from_arm(arm)
                        .with_context(|| format!("panel.cycle names {arm}, which is not a mode"))
                })
                .collect::<Result<Vec<_>>>()?;
            state.sidebar = Sidebar::new(
                PanelMode::from_arm(panel_settings.start_mode.arm()).unwrap_or(PanelMode::Closed),
                limits.cols,
                cycle,
                fx_config,
                &panel_tabs,
                &panel_settings.start_tab,
                panel_settings.design,
            );
            state
                .sidebar
                .start_hud_tab(&panel_settings.start_tab, &panel_settings.hud_tabs);
            // The column's tab is an index into the painted order, so the order is applied first: the
            // first publish applies the same one, and the seeded index then names the same tab.
            super::sidebar_feed::strip::apply_order(&panel_tabs, &panel_tab_groups, state.sidebar.registry());
            super::sidebar_feed::strip::seed_column(&state.sidebar);
            // A process that reopens a session opens its panel where the last change left it; a session with no
            // saved panel state keeps panel.startMode. A sidecar that cannot be read is named, not ignored.
            if let Some(file) = chat.session_file() {
                match refresh::read_panel_prefs(&file) {
                    Ok(Some(saved)) => {
                        state.sidebar.restore(&saved);
                        state.panel_saved = Some((file, Some(saved)));
                    }
                    Ok(None) => {}
                    // The first publish writes the panel's state over the unreadable file, without a second warning.
                    Err(reason) => {
                        state.push_warning(reason);
                        state.panel_saved = Some((file, None));
                    }
                }
            }
            state.sidebar.fx_adopt(fx);
            state.approvals_dir = Some(
                setup
                    .cwd
                    .join(&setup.loaded.settings.get::<ApprovalsSettings>().dir),
            );
            let chat_settings = &setup.loaded.settings.get::<ChatSettings>();
            let tui_settings = setup
                .loaded
                .settings
                .get::<frank_settings::tui::TuiSettings>();
            state.set_paste_marker(
                tui_settings.paste_marker_lines,
                tui_settings.paste_marker_chars,
            );
            if let Some(buffer) = crate::app::clock::paced_reveal(chat_settings, prefs.static_spinner) {
                state.pace_stream(buffer);
            }
            let (prompt_log, earlier_prompts) = PromptLog::open(
                &agent_dir.join(prompt_log::FILE),
                prefs.input_history_file_limit,
                prefs.input_history_entry_max_bytes,
            );
            state
                .input
                .seed_history(earlier_prompts, prefs.input_history_limit);
            state.prompt_log = prompt_log;
            state
        };
        if let Some(line) = daemon_started {
            ui_state.push_notice(line);
        }
        for warning in ext_warnings {
            ui_state.push_warning(warning);
        }
        let resumed = chat
            .session_file()
            .as_deref()
            .and_then(refresh::snapshot_key)
            .and_then(|key| refresh::take_snapshot(&snapshot_dir, &key));
        // Only a refresh leaves a snapshot, so any other start runs no loop.
        let mut saved_loop = None;
        if let Some(snapshot) = resumed {
            // A message the daemon refuses goes back into the box above the draft.
            let mut refused = Vec::new();
            // The daemon keeps its queue across the exec and `draw_branch` has adopted it, so only a
            // message it no longer holds (a chat with no daemon behind it holds none) is sent.
            for message in &snapshot.steers {
                if ui_state.reclaim_queued(true, message) {
                    continue;
                }
                let images = message.clone().into_images();
                match chat.steer_images(&message.text(), images.clone(), false).await {
                    Ok((client_id, text, id)) => ui_state.queue_steer(client_id, text, id, images),
                    Err(error) => {
                        refused.push(message.clone());
                        ui_state.push_error(format!("{error:#}"));
                    }
                }
            }
            for message in &snapshot.follow_ups {
                if ui_state.reclaim_queued(false, message) {
                    continue;
                }
                let images = message.clone().into_images();
                match chat.follow_up_images(&message.text(), images.clone()).await {
                    Ok((text, id)) => ui_state.queue_follow_up(text, id, images),
                    Err(error) => {
                        refused.push(message.clone());
                        ui_state.push_error(format!("{error:#}"));
                    }
                }
            }
            ui_state.put_back(vec![snapshot.draft.clone()], "\n\n");
            ui_state.put_back(refused, "\n\n");
            ui_state.restore_scroll(snapshot.follow, snapshot.scroll);
            if let Some(panel) = &snapshot.panel {
                ui_state.sidebar.restore(panel);
            }
            saved_loop = snapshot.active_loop.as_ref().map(|saved| {
                let active = ActiveLoop::restore(saved, std::time::Instant::now(), frank_types::now_ms());
                ui_state.set_loop_label(Some(active.label(&app.text_table.tui.r#loop)));
                active
            });
            let notice = resumed_notice(*build, &snapshot, ui_state.texts());
            ui_state.push_row_notice(notice);
            if prefs.resumed_changelog && snapshot.build_sha != build.sha {
                if let Some(section) = changelog::since(&snapshot) {
                    ui_state.push_row_notice(section);
                }
            }
        }
        if resume {
            cmd_session::resume(&chat, &mut ui_state, look.picker_max_visible).await;
        }
        // The first reply and the question close the start, so the question is the last line above the box.
        if let Some(reply) = &first {
            let line = fill(
                &ui_state.texts().first_start_reply,
                &[("title", reply.title.as_str()), ("reply", reply.text.as_str())],
            );
            let ask = ui_state.texts().first_start_ask.clone();
            ui_state.push_notice(line);
            ui_state.push_notice(ask);
        }
        ui_state.set_scan_sink(scan_tx);
        // `spawn_reader` asked the terminal synchronously, so the probe's answer is final here: the
        // surface opens on the first draw, which writes its parts.
        if tsp::native_surface() {
            let fullscreen = matches!(
                setup.loaded.settings.get::<ChatSettings>().tui_mode,
                TuiMode::Fullscreen
            );
            open_native_surface(fullscreen)?;
        }
        start_trace("ui built", trace_at);
        let hub_at = tokio::time::Instant::now() + prefs.hub_poll;
        let look_at = tokio::time::Instant::now() + prefs.look_poll;
        let journal = ui_state
            .approvals_dir
            .as_deref()
            .and_then(journal_watch::open);
        let mut ui = Ui {
            app: &app,
            agent_dir: &agent_dir,
            prefs,
            tab_places: Vec::new(),
            look,
            provider,
            cancel,
            leaving,
            reply_kept: &reply_kept,
            state: ui_state,
            chat: chat.clone(),
            asks,
            warnings: warning_rx,
            btw,
            scan,
            paste_tx,
            paste,
            queue,
            build_refresh,
            look_wake,
            keyboard_query_timeout,
            key_burst_max_bytes,
            paste_marker_chars,
            native_surface,
            tern_submit: false,
            tern_held: std::collections::VecDeque::new(),
            tern_earlier: false,
            program_status: ProgramStatusReporter::new(program_status),
            program_settled: ProgramStatus::Idle,
            approvals_poll: Duration::from_millis(
                setup
                    .loaded
                    .settings
                    .get::<ApprovalsSettings>()
                    .poll_ms
                    .max(1),
            ),
            approvals_idle_poll: Duration::from_millis(
                setup
                    .loaded
                    .settings
                    .get::<ApprovalsSettings>()
                    .idle_period_ms(),
            ),
            approval_at: Some(tokio::time::Instant::now()),
            journal,
            approval_warned: false,
            peer_poll: None,
            thinking_levels,
            commands_stamp,
            terminal,
            sample: Duration::from_millis(panel_settings.sample_ms),
            stall_ms: setup.loaded.settings.get::<ChatSettings>().stall_ms,
            layout_log_per_minute: setup
                .loaded
                .settings
                .get::<ChatSettings>()
                .layout_log_per_minute,
            phase_input_ms: 0,
            phase_daemon_ms: 0,
            phase_layout_ms: 0,
            phase_paint_ms: 0,
            stall_event: String::new(),
            hold_stall: false,
            last_tick_key: None,
            panel_last: None,
            panel_shown: None,
            settings_rows: None,
            jobs_running: false,
            feed_held: false,
            document: None,
            devices: None,
            where_runs: None,
            daemon_lanes: Vec::new(),
            daemon_roots: Vec::new(),
            daemon_queue: Vec::new(),
            feed: feed_rx,
            profile: None,
            panel_start,
            panel_task: None,
            machine: None,
            models: ModelsCache::default(),
            copy_task: None,
            switching: None,
            waiting: std::collections::VecDeque::new(),
            held: Vec::new(),
            line_seq: 0,
            sending_line: None,
            resend_at: None,
            drain_noted: false,
            settings_reload_pending: false,
            refollow: false,
            info_task: None,
            info_urls: None,
            info_paste: None,
            session_dir: flags.session_dir.map(PathBuf::from),
            limits,
            panel_tabs,
            panel_tab_groups,
            gate: setup.loaded.settings.get::<GateSettings>().clone(),
            loaded_settings: &setup.loaded.settings,
            settings: setup.global_only.settings.clone(),
            git: None,
            git_start,
            mouse: false,
            restart: false,
            cause: Cause::Asked,
            probe: None,
            watch: None,
            watch_start: reload.enabled,
            binary,
            poll: reload.poll,
            hub_at,
            look_files: LookFiles::new(
                setup.global_file.clone(),
                setup
                    .cwd
                    .join(&setup.app.project_config_dir)
                    .join(frank_settings::FILE),
                chat_theme::theme_dir(&setup.agent_dir),
                setup.agent_dir.join(frank_loader::profile::PROFILES_DIR),
            ),
            look_at,
            activity_at: None,
            task_tail_bytes: setup
                .loaded
                .settings
                .get::<ChatSettings>()
                .task_tail_max_bytes,
            task_tail_poll: Duration::from_millis(
                setup
                    .loaded
                    .settings
                    .get::<ChatSettings>()
                    .task_tail_poll_ms
                    .max(1),
            ),
            pin_task_card: setup.loaded.settings.get::<ChatSettings>().pin_task_card,
            agent_messages: setup.loaded.settings.get::<ChatSettings>().agent_messages,
            tail_at: tokio::time::Instant::now(),
            build: *build,
            snapshot_dir,
            frame: crate::app::clock::frame_period(setup.loaded.settings.get::<ChatSettings>()),
            loop_limits: LoopLimits::from_settings(setup.loaded.settings.get::<ChatSettings>()),
            active_loop: saved_loop,
            active_goal: None,
            goal_reason: None,
            goal_turn_cap: None,
            goal_turns: 0,
            viewport: None,
            panel_rect: None,
            frame_copy: None,
            resized: false,
            selecting: false,
            copying_selection: false,
            copy_flash: None,
            child_flash: None,
            quit: QuitConfirm::default(),
            daemon: DaemonPaths::resolve(
                &setup.global_only.settings.get::<DaemonSettings>().dir,
                &agent_dir,
            )
            .map_err(|error| anyhow::anyhow!("daemon.dir: {error}"))?,
            cancel_pending: None,
            fx_presets: setup.loaded.settings.get::<FxPresetsSettings>().clone(),
            preview_frame: Duration::from_millis(
                setup
                    .loaded
                    .settings
                    .get::<PanelSettings>()
                    .fx_frame_ms
                    .max(1),
            ),
            preview_motion: setup.loaded.settings.get::<PanelSettings>().motion,
            preview_loop: None,
            running_loops: Vec::new(),
        };
        // A resumed session starts with the goal it recorded, paused until `/goal resume`.
        ui.restore_goal(&chat);
        let result: Result<()> = {
            let mut running = pin!(ui.run(&mut chat, &mut keys));
            tokio::select! {
                result = &mut running => result,
                () = super::super::hangup::hung_up(&mut hangup) => Ok(()),
            }
        };
        terminal::disarm_suspend();
        // A verdict answered on a peer's prompt is sent before the chat exits, whichever way it exits.
        ui.flush_peer_verdicts(&chat).await;
        // The run is over: the record this chat wrote is cleared, so none outlives it. The write result is
        // dropped, as a status report never fails the chat.
        let _ = ui.program_status.publish(&ProgramStatus::Clear);
        result
    })
    .await;
    // Best effort, the terminal is going away.
    let _ = close_native_surface();
    drop(restore);
    // A hung-up terminal has no reader left to wake the loop and nothing left to draw on, so its
    // close gets `chat.hangupSecs` and no final draw. A live terminal waits for the close.
    let hung_up = terminal::tty_fd().is_some_and(super::super::hangup::gone);
    let argv_max = setup
        .loaded
        .settings
        .get::<frank_settings::chat::ChatSettings>()
        .exit_sender_argv_max_chars;
    let sighup = hung_up.then(|| frank_headless::signals::Shutdown {
        exit_code: 128 + libc::SIGHUP,
        signal: libc::SIGHUP,
        reason: frank_proc::signal_sender::exit_reason(libc::SIGHUP, "SIGHUP", argv_max),
    });
    note_chat_end(
        &result,
        hung_up,
        leaving.is_cancelled(),
        sighup.as_ref().map(|shutdown| shutdown.reason.as_str()),
    );
    super::super::hangup::set_running(false);
    if !hung_up {
        if result.is_ok()
            && chat.session_file().is_some()
            && let Some(id) = chat.session_id()
        {
            // Queued, not printed: a std stderr macro blocks on a stalled terminal and panics when a
            // hung-up tty refuses it, and a goodbye that cannot be written must not hold or end the run.
            if reply_kept.get() {
                sink::write_stderr(format!("{reply_kept_hint}\n").into_bytes());
            }
            sink::write_stderr(format!("{}\n", fill(&resume_hint, &[("id", &id)])).into_bytes());
            terminal::drain_output();
        }
        chat.close().await;
        write_draw_io();
        return result;
    }
    let bound =
        super::super::hangup::deadline(setup.loaded.settings.get::<ChatSettings>().hangup_secs);
    // A watchdog that fires lands after `run_chat` returns, so it carries the code this run would
    // have ended with rather than turning a failure into a silent success.
    let disarm = super::super::hangup::arm_exit_watchdog(bound, i32::from(result.is_err()), sighup);
    let _ = super::super::hangup::bounded(chat.close(), bound).await;
    // Deliberately kept armed: a `Chat` drop that blocks past the bound must still end the process.
    std::mem::forget(disarm);
    write_draw_io();
    result
}

/// Writes the draw-path counts to stderr when `FRANK_DRAW_IO=1`, and waits for them with the
/// bounded drain, so the process does not exit ahead of the write.
fn write_draw_io() {
    if env::var("FRANK_DRAW_IO").as_deref() == Ok("1") {
        sink::write_stderr(
            format!(
                "draw_path_io={} frames={} unchanged={}\n",
                super::super::state::footer::draw_path_io(),
                super::super::state::footer::draw_frames(),
                super::super::state::footer::unchanged_draws()
            )
            .into_bytes(),
        );
        terminal::drain_output();
    }
}
/// What `run_chat` reads once the start steps have produced a chat.
struct Started {
    prefs: ChatPrefs,
    look: Look,
    theme: chat_theme::Look,
    cwd: String,
    git_cwd: PathBuf,
    snapshot_dir: PathBuf,
    terminal: Tui,
    restore: Restore,
    warning_rx: mpsc::UnboundedReceiver<String>,
    _warning_sink: WarningSinkGuard,
    keys: mpsc::UnboundedReceiver<Event>,
    keyboard_query_timeout: Duration,
    key_burst_max_bytes: usize,
    paste_marker_chars: usize,
    native_surface: bool,
    program_status: bool,
    hangup: Option<super::super::hangup::Hangup>,
    trace_at: Instant,
    daemon_started: Option<String>,
    chat: RemoteChat,
    fx: FxRunner,
    /// The reply of the first-start screen, when the person signed in on it.
    first: Option<frank_commands::first_start::Reply>,
}
/// The fallible start steps, from the theme probe to the daemon connection. A `?` here returns to
/// `run_chat`, which writes the error as the chat's exit line. The guards this creates (the
/// terminal, `Restore` and the warning sink) are dropped when this returns an error.
#[allow(clippy::too_many_arguments)]
async fn start_chat(
    app: &frank_config::app::AppDoc,
    setup: &Setup,
    agent_dir: &Path,
    model: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    resume: bool,
    build: &BuildId,
    early: terminal::EarlyRaw,
    runtime: Arc<dyn ChatRuntime>,
    leaving: &CancellationToken,
) -> Result<Option<Started>> {
    probe_background(setup);
    let (prefs, warnings) = ChatPrefs::resolve(
        app,
        &setup.loaded.settings,
        agent_dir,
        flags.overrides.no_themes,
    )?;
    // The signal path reads this: a SIGHUP waits no longer than a closed terminal does.
    super::super::hangup::set_secs(setup.loaded.settings.get::<ChatSettings>().hangup_secs);
    runtime::setup::print_warnings(&warnings);
    let (look, theme) = look_map::look_at_startup(&prefs, &app.text_table, agent_dir)?;
    check_look(&look)?;
    let cwd = env::current_dir()
        .context("reading the working directory")?
        .to_string_lossy()
        .into_owned();
    let git_cwd = PathBuf::from(&cwd);
    // The screen opens before the session is asked for. Everything the empty frame draws is here
    // already, and the daemon takes a few hundred milliseconds to hand back a session, so a start
    // that waited for it showed a terminal that answered nothing. The session's own frame replaces
    // this one as soon as the daemon answers.
    // The guard's saved mode goes back first, so the raw mode `start` sets is recorded over the cooked one.
    // Without a terminal the screen cannot open (the start fails with ENXIO on the tty), so say how to run headless instead.
    if !std::io::stdin().is_terminal() {
        bail!("the chat needs a terminal; for a run without one, use frank -p \"...\"");
    }
    early.disarm();
    let mut terminal =
        terminal::start(match setup.loaded.settings.get::<ChatSettings>().tui_mode {
            TuiMode::Fullscreen => terminal::Screen::Alternate,
            TuiMode::Regular => terminal::Screen::Main,
        })
        .context("entering the terminal")?;
    let restore = Restore;
    let (warning_tx, warning_rx) = tokio::sync::mpsc::unbounded_channel();
    runtime::setup::set_warning_sink(Some(warning_tx.clone()));
    let _warning_sink = WarningSinkGuard;
    enable_paste().context("enabling bracketed paste")?;
    let (key_tx, mut keys) = mpsc::unbounded_channel::<Event>();
    let keyboard_query_timeout = Duration::from_millis(
        setup
            .loaded
            .settings
            .get::<ChatSettings>()
            .keyboard_query_timeout_ms,
    );
    let tui_settings = setup
        .loaded
        .settings
        .get::<frank_settings::tui::TuiSettings>();
    let key_burst_max_bytes = tui_settings.key_burst_max_bytes;
    let paste_marker_chars = tui_settings.paste_marker_chars;
    let native_surface = setup.loaded.settings.get::<ChatSettings>().native_surface;
    let program_status = setup.loaded.settings.get::<ChatSettings>().program_status;
    let replay = key_tx.clone();
    spawn_reader(
        key_tx,
        keyboard_query_timeout,
        key_burst_max_bytes,
        paste_marker_chars,
        native_surface,
    )?;
    // Armed after the splice, which is what makes `terminal::tty_fd` answer the real tty.
    let tty = terminal::tty_fd();
    let hangup = tty.and_then(super::super::hangup::watch);
    super::super::hangup::set_running(true);
    let trace_at = std::time::Instant::now();
    start_trace("painted", trace_at);
    let snapshot_dir = refresh::snapshot_dir(agent_dir);
    let reloaded = flags
        .session
        .map(Path::new)
        .and_then(refresh::snapshot_key)
        .is_some_and(|key| refresh::pending(&snapshot_dir, &key));
    let text = if reloaded {
        theme.restart_reloading_status.as_str()
    } else {
        theme.restart_starting_status.as_str()
    };
    let first = format!("F R A N K   /   {text}");
    let second = format!(
        "v{} ({})   ·   {}",
        build.version,
        build.sha,
        project_label(Path::new(&cwd))
    );
    let header = Header {
        first: &first,
        second: &second,
    };
    let phase = StartPhase::new();
    let waiting = Starting {
        text,
        phase: &phase,
        motion: setup.loaded.settings.get::<PanelSettings>().motion,
        fx_frame: Duration::from_millis(setup.loaded.settings.get::<PanelSettings>().fx_frame_ms.max(1))
            .max(crate::app::clock::frame_period(setup.loaded.settings.get::<ChatSettings>())),
        header,
    };
    let fx = FxRunner::new(fx_map::fx_config(&setup.loaded.settings, &theme)?);
    // With nobody signed in and no model or session named, the first screen asks who answers. A start
    // that names one of those, or resumes a stored session, skips it and runs as before. A bare
    // `--resume` with no stored session takes the first-start path instead of opening a session.
    let resume_has_sessions = if resume {
        let root = setup.sessions_root(flags.session_dir)?;
        let dirs = runtime::setup::session_dir(
            flags.session_dir,
            &setup.app.session_dir_env,
            env::var(&setup.app.session_dir_env).ok().as_deref(),
            setup.loaded.settings.session_dir.as_deref(),
            Path::new(&cwd),
            &root,
        )?;
        !frank_session::session::SessionListing::in_project_dirs(&dirs.root, &dirs.dir, false)
            .is_empty()
    } else {
        false
    };
    let first_reply = if model.is_none()
        && (!resume || !resume_has_sessions)
        && flags.session.is_none()
        && flags.fork.is_none()
        && flags.session_id.is_none()
        && flags.claimed.is_none()
        && !flags.continue_session
        && frank_commands::first_start::needed(setup).await?
    {
        // This screen waits on keys alone, so a signal that says the process is ending closes it here.
        let answered = tokio::select! {
            answered = first_start::run(
                &mut terminal,
                &mut keys,
                &look,
                &prefs,
                &theme,
                header,
                setup,
            ) => answered?,
            () = leaving.cancelled() => None,
        };
        let Some(reply) = answered else {
            super::super::hangup::set_running(false);
            return Ok(None);
        };
        Some(reply)
    } else {
        None
    };
    let model = first_reply.as_ref().map_or(model, |reply| Some(reply.selector.as_str()));
    // The chat is a client: the session lives in the daemon, so its tools and its turn outlive
    // this process. The ask dialog runs in this process, so the daemon's asks are answered here.
    let (connected, fx, typed) =
        while_starting(&mut terminal, &look, &prefs, &theme, waiting, fx, &mut keys, async {
            let chat_env = ChatEnv {
                settings: setup.loaded.settings.clone(),
                agent_dir: agent_dir.to_path_buf(),
                cwd: PathBuf::from(&cwd),
                app: app.clone(),
            };
            let overrides = OpenOverrides { plan: flags.overrides.plan, advisor: flags.overrides.advisor, approval_mode: flags.overrides.approval_mode,
                enabled_models: flags.overrides.enabled_models.clone(),
                no_context_files: flags.overrides.no_context_files,
                no_skills: flags.overrides.no_skills,
                no_prompt_templates: flags.overrides.no_prompt_templates,
                no_themes: flags.overrides.no_themes,
                no_extensions: flags.overrides.no_extensions,
                no_mcp: flags.overrides.no_mcp,
                offline: flags.overrides.offline,
            };
            let open = OpenFlags {
                no_session: flags.no_session,
                session: flags.session,
                fork: flags.fork,
                session_id: flags.session_id, continue_session: flags.continue_session,
                name: flags.name,
                session_dir: flags.session_dir,
                overrides: &overrides,
            };
            let target = frank_chat_remote::daemon_target::ChatTarget::resolve(
                &chat_env,
                runtime,
                Path::new(&cwd),
                model,
                flags.overrides.thinking,
                trust_override,
                &open,
            )
            .await?;
            start_trace("target resolved", trace_at);
            let mut target = target.with_open_build(build.sha);
            let daemon_started = target.take_started();
            let chat = target
                .connect(
                    &setup.loaded.settings,
                    app,
                    trust_override,
                    entries::names(),
                    Some(&phase),
                )
                .await?
                .with_build(build.sha);
            chat.set_warning_sink(warning_tx.clone());
            start_trace("connected", trace_at);
            anyhow::Ok((daemon_started, chat))
        })
        .await?;
    let (daemon_started, chat) = connected?;
    // Every key typed on the start screen goes back into the chat's key channel in the order it arrived, so
    // the chat handles each one as it would have on the chat: a submitted line runs its command or prompt once.
    for event in typed {
        replay
            .send(event)
            .map_err(|_| anyhow::anyhow!("the key channel closed during startup"))?;
    }
    Ok(Some(Started {
        prefs,
        look,
        theme,
        cwd,
        git_cwd,
        snapshot_dir,
        terminal,
        restore,
        warning_rx,
        _warning_sink,
        keys,
        keyboard_query_timeout,
        key_burst_max_bytes,
        paste_marker_chars,
        native_surface,
        program_status,
        hangup,
        trace_at,
        daemon_started,
        chat,
        fx,
        first: first_reply,
    }))
}
/// Rejects a resolved theme look this build cannot run. Runs before the terminal is entered.
pub(in crate::app) fn check_look(look: &Look) -> Result<()> {
    if look.theme.spinner_frames.0.is_empty() {
        bail!("the theme's spinnerFrames is empty");
    }
    if look.theme.spinner_interval_ms == 0 {
        bail!("the theme's spinnerIntervalMs must be above 0");
    }
    if look.theme.footer.activity_interval_ms == 0 {
        bail!("the theme's footer activityIntervalMs must be above 0");
    }
    if look.theme.footer.spinner_frames.0.is_empty() {
        bail!("the theme's footer spinnerFrames is empty");
    }
    if look.theme.footer.bar_width_cells == 0 {
        bail!("the theme's footer barWidthCells must be above 0");
    }
    Ok(())
}
/// A `[panel]` size as the `u16` the layout takes. A value past `u16::MAX` is the widest it can draw.
pub(in crate::app) fn limit(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}
