//! `/daemon [status|start|restart|stop]`: the chat's own control over the daemon it runs on, the
//! same start, drain and status code `frank daemon` runs (`daemon_spawn`), with the chat's
//! reattach (`RemoteChat::rejoin`) closing the loop after a start or a restart. `stop` asks first
//! when other sessions run on the daemon, in the picker the chat already uses for choices.
//!
//! Source: old Frank `daemon_cmd.rs` for the verbs; the confirm is the picker shape of `/profile`
//! (`cmd_profile.rs`). jcode's `/server` and prime-agent have no in-chat daemon control.

use frank_rpc::client::UnixClient;
use frank_rpc::protocol::DaemonStatus;
use frank_tui_chat::chat::SelectItem;
use frank_panel_wire::SessionPhase;
use frank_fmt::text::fill;

use super::remote::{Relaunch, RemoteChat as Chat};
use super::state::{ChatState, Pick, PickRow};
use frank_daemon_control::daemon_spawn;

const STOP: &str = "stop";
const KEEP: &str = "keep";

/// What `/daemon` was asked to do. A bare `/daemon` is `Status`; `stop --yes` skips the confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonCmd {
    Status,
    Start,
    Restart,
    Stop { confirmed: bool },
}

impl DaemonCmd {
    /// The subcommand in `rest`, or `None` for words `/daemon` does not know.
    pub fn parse(rest: &str) -> Option<Self> {
        let mut words = rest.split_whitespace();
        let parsed = match (words.next(), words.next(), words.next()) {
            (None | Some("status"), None, None) => Self::Status,
            (Some("start"), None, None) => Self::Start,
            (Some("restart"), None, None) => Self::Restart,
            (Some("stop"), None, None) => Self::Stop { confirmed: false },
            (Some("stop"), Some("--yes"), None) => Self::Stop { confirmed: true },
            _ => return None,
        };
        Some(parsed)
    }
}

/// Runs one `/daemon` command.
pub async fn daemon(chat: &Chat, state: &mut ChatState, rest: &str, max_visible: usize) {
    let Some(command) = DaemonCmd::parse(rest) else {
        let usage = state.texts().daemon_usage.clone();
        state.push_error(usage);
        return;
    };
    let Some(relaunch) = chat.relaunch() else {
        let refusal = state.texts().daemon_no_control.clone();
        state.push_error(refusal);
        return;
    };
    match command {
        DaemonCmd::Status => status(relaunch, state).await,
        DaemonCmd::Start => start(chat, relaunch, state).await,
        DaemonCmd::Restart => restart(chat, relaunch, state).await,
        DaemonCmd::Stop { confirmed } => stop(chat, relaunch, state, confirmed, max_visible).await,
    }
}

/// Applies the row the `/daemon stop` confirm picker chose.
pub async fn choose(chat: &Chat, state: &mut ChatState, value: &str) {
    let Some(relaunch) = chat.relaunch() else {
        return;
    };
    if value == STOP {
        drain(relaunch, state).await;
    } else {
        let kept = state.texts().daemon_kept.clone();
        state.push_notice(kept);
    }
}

async fn status(relaunch: &Relaunch, state: &mut ChatState) {
    let Some(status) = daemon_spawn::probe(&relaunch.paths.socket()).await else {
        let none = state.texts().daemon_not_running.clone();
        state.push_notice(none);
        return;
    };
    let texts = state.texts();
    let line = fill(
        &texts.daemon_status_format,
        &[
            ("pid", status.pid.to_string().as_str()),
            ("build", status.build.as_str()),
            ("uptime", status.uptime_secs.to_string().as_str()),
            ("sessions", status.sessions.to_string().as_str()),
        ],
    );
    let drift = drift(&status, texts).await;
    state.push_notice(format!("{line}\n{drift}"));
}

/// How the daemon's build stands against the `frank` on disk at the path this chat launched from.
async fn drift(status: &DaemonStatus, texts: &frank_theme::chat_theme::Look) -> String {
    let installed = tokio::task::spawn_blocking(|| {
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| anyhow::anyhow!("{} has no directory", exe.display()))?;
        frank_update::update::installed(dir)
    })
    .await;
    match installed {
        Ok(Ok(installed)) if installed.sha == status.build => fill(
            &texts.daemon_drift_same,
            &[("build", status.build.as_str())],
        ),
        Ok(Ok(installed)) => fill(
            &texts.daemon_drift_format,
            &[
                ("installed", installed.sha.as_str()),
                ("build", status.build.as_str()),
            ],
        ),
        Ok(Err(error)) => fill(
            &texts.daemon_drift_unknown,
            &[("reason", format!("{error:#}").as_str())],
        ),
        Err(error) => fill(
            &texts.daemon_drift_unknown,
            &[("reason", error.to_string().as_str())],
        ),
    }
}

async fn start(chat: &Chat, relaunch: &Relaunch, state: &mut ChatState) {
    match daemon_spawn::start(&relaunch.paths, &relaunch.limits, relaunch.timeout).await {
        Ok(started) => {
            let texts = state.texts();
            let template = if started.already {
                &texts.daemon_already_format
            } else {
                &texts.daemon_started_format
            };
            let notice = fill(template, &[("pid", started.pid.to_string().as_str())]);
            state.push_notice(notice);
            if !started.already || chat.is_cut() {
                reattach(chat, state).await;
            }
        }
        Err(error) => state.push_error(error.to_string()),
    }
}

/// Hands the daemon's lanes to the installed build: the stop is a handover, so it refuses new work
/// and exits at once with every running lane left resumable instead of draining for
/// `daemon.drainSecs` and cancelling what is left. The start then continues each lane from its
/// transcript.
async fn restart(chat: &Chat, relaunch: &Relaunch, state: &mut ChatState) {
    let budget = daemon_spawn::drain_budget(&relaunch.limits);
    if let Err(error) =
        daemon_spawn::stop_running(&relaunch.paths, daemon_spawn::Stop::Handover, budget).await
    {
        state.push_error(error);
        return;
    }
    if let Err(error) =
        daemon_spawn::start(&relaunch.paths, &relaunch.limits, relaunch.timeout).await
    {
        state.push_error(error.to_string());
        return;
    }
    reattach(chat, state).await;
}

async fn stop(
    chat: &Chat,
    relaunch: &Relaunch,
    state: &mut ChatState,
    confirmed: bool,
    max_visible: usize,
) {
    if !confirmed {
        let others = other_sessions(chat, relaunch).await;
        if others > 0 {
            let texts = state.texts();
            let ask = fill(
                &texts.daemon_stop_ask_format,
                &[("count", others.to_string().as_str())],
            );
            let rows = confirm_rows(texts);
            state.push_notice(ask);
            state.open_pick(
                Pick::Daemon,
                rows,
                String::new(),
                KEEP.to_owned(),
                max_visible,
            );
            return;
        }
    }
    drain(relaunch, state).await;
}

/// Drains the daemon and says which pid stopped. The chat finds its connection closed on its next
/// turn or idle wait and reattaches as it does for any lost daemon.
async fn drain(relaunch: &Relaunch, state: &mut ChatState) {
    let budget = daemon_spawn::drain_budget(&relaunch.limits);
    match daemon_spawn::stop_running(&relaunch.paths, daemon_spawn::Stop::Drain, budget).await {
        Ok(Some(stopped)) => {
            let notice = fill(
                &state.texts().daemon_stopped_format,
                &[("pid", stopped.stopped().to_string().as_str())],
            );
            state.push_notice(notice);
        }
        Ok(None) => {
            let none = state.texts().daemon_not_running.clone();
            state.push_notice(none);
        }
        Err(error) => state.push_error(error),
    }
}

/// How many sessions other than this chat's are loaded on the daemon. Zero when nothing answers.
async fn other_sessions(chat: &Chat, relaunch: &Relaunch) -> usize {
    let Ok(mut client) = UnixClient::connect(&relaunch.paths.socket()).await else {
        return 0;
    };
    let Ok(sessions) = client.sessions().await else {
        return 0;
    };
    let own = chat.session_id();
    sessions
        .iter()
        .filter(|session| own.as_deref() != Some(session.id.as_str()))
        .filter(|session| session.state != SessionPhase::Unloaded)
        .count()
}

fn confirm_rows(texts: &frank_theme::chat_theme::Look) -> Vec<PickRow> {
    [
        (KEEP, texts.daemon_stop_keep.as_str(), true),
        (STOP, texts.daemon_stop_confirm.as_str(), false),
    ]
    .into_iter()
    .map(|(value, label, current)| PickRow {
        item: SelectItem {
            value: value.to_owned(),
            label: label.to_owned(),
            description: None,
            hint: None,
            directory: false,
        },
        search: label.to_owned(),
        default: false,
        current,
    })
    .collect()
}

async fn reattach(chat: &Chat, state: &mut ChatState) {
    // A cut chat is redialled by the idle loop (`reattach_idle`), where keys stay live; a dial here would block the loop.
    if chat.is_cut() {
        state.push_warning("the daemon is down; retrying".to_owned());
    } else if let Err(error) = chat.rejoin().await {
        state.push_error(format!("{error:#}"));
    }
    if let Some(rejoin) = chat.take_rejoined() {
        state.draw_rejoin(&rejoin, &chat.history());
    }
    for warning in chat.take_warnings() {
        state.push_warning(warning);
    }
}
