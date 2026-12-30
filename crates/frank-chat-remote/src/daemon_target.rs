//! Where a chat's session lives: the daemon's socket, and the session it opens or attaches to.
//!
//! The chat is a client. A bare `frank` starts the daemon when `daemon.autoStart` is on, attaches to
//! the newest root session for this project when one is there, and otherwise opens a new one.
//! `-c` continues, `--session` names one, `--fork` forks one, `--no-session` runs without a file.
//! A closed chat detaches: the session and its turns keep running in the daemon.
//!
//! Source: old Frank `crates/frank_chat/src/daemon_spawn.rs` and `daemon_child.rs` for the start
//! and attach order. The wire is `frank_rpc::protocol`; no old Frank session type comes across.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_config::app::AppDoc;
use frank_rpc::commands::open::OpenRequest;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::Target as OpenTarget;
use frank_session::session::ForkCopyGuard;
use frank_settings::chat::{ChatSettings, Placement};
use frank_settings::{Settings, daemon::DaemonSettings};
use frank_types::ThinkingLevel;

use crate::env::{ChatEnv, ChatRuntime, ForkCopy, OpenFlags, OutsideHandle, Started};
use crate::remote::{ChatInner, Connect, Local, Relaunch, RemoteChat, not_opened};

/// The phase the chat's start is in, read by the waiting frame on each redraw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenPhase {
    #[default]
    Opening,
    DaemonBusy,
}

/// A share of the start's phase between the connect and the frame that draws it.
#[derive(Clone, Default)]
pub struct StartPhase(Rc<Cell<OpenPhase>>);

impl StartPhase {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set(&self, phase: OpenPhase) {
        self.0.set(phase);
    }

    pub fn get(&self) -> OpenPhase {
        self.0.get()
    }
}

/// The daemon socket and the session the chat opens on it, or the session it runs itself.
pub struct ChatTarget {
    /// The socket the chat talks to, resolved once so a caller can borrow it.
    socket: PathBuf,
    /// The daemon's open. `None` when the chat runs its session outside.
    open: Option<OpenRequest>,
    /// The session an outside chat runs its turns on. `Some` exactly when `chat.placement` is
    /// outside, so the placement needs no field of its own.
    outside: Option<OutsideHandle>,
    /// The line for the daemon this resolve started, `None` when one already answered. The chat
    /// posts it as a notice; printing it would land in the terminal under the chat's frame.
    started: Option<String>,
    /// What the chat needs to start the daemon again if it loses its own.
    relaunch: Relaunch,
    /// The copy a `--fork` made. It stays once the chat's open is written to the daemon.
    fork_copy: Option<ForkCopyGuard>,
}

impl ChatTarget {
    /// Resolves the daemon's directory and the session to open, and starts the daemon when
    /// `daemon.autoStart` allows it.
    pub async fn resolve(
        env: &ChatEnv,
        runtime: Arc<dyn ChatRuntime>,
        cwd: &Path,
        model: Option<&str>,
        thinking: Option<ThinkingLevel>,
        trust_override: Option<bool>,
        flags: &OpenFlags<'_>,
    ) -> Result<Self> {
        let settings = &env.settings;
        let agent_dir = env.agent_dir.as_path();
        if matches!(settings.get::<ChatSettings>().placement, Placement::Outside) {
            return Self::resolve_outside(env, runtime, cwd, model, thinking, trust_override, flags)
                .await;
        }
        let daemon: &DaemonSettings = settings.get::<DaemonSettings>();
        let paths = DaemonPaths::resolve(&daemon.dir, agent_dir)
            .map_err(|error| anyhow::anyhow!("daemon.dir: {error}"))?;
        // A `--fork` is copied before any daemon is started, so an invalid source fails here with no
        // daemon started. The copy runs on a blocking thread so the starting frame keeps drawing.
        let fork = match flags.fork {
            Some(fork) => {
                let flag_dir = flags.session_dir.map(Path::to_path_buf);
                let env_name = env.app.session_dir_env.clone();
                let settings_dir = env.settings.session_dir.clone();
                let cwd = env.cwd.clone();
                let sessions_root = env.agent_dir.join(&env.app.sessions_dir_name);
                let fork = fork.to_owned();
                let runtime = runtime.clone();
                let copy = tokio::task::spawn_blocking(move || {
                    runtime.fork_for_daemon(
                        flag_dir,
                        env_name,
                        settings_dir,
                        cwd,
                        sessions_root,
                        fork,
                    )
                })
                .await
                .context("the fork copy task")??;
                Some(copy)
            }
            None => None,
        };
        let (fork, fork_copy) = match fork {
            Some(ForkCopy { id, dir, copy }) => (Some((id, dir)), Some(copy)),
            None => (None, None),
        };
        let limits = runtime.daemon_limits(settings, agent_dir);
        let timeout = Duration::from_millis(daemon.start_timeout_ms);
        let started: Result<Option<String>> = async {
            let mut started = None;
            let answering = runtime.probe(&paths.socket()).await;
            if runtime.start_due(answering.as_ref()) {
                if !daemon.auto_start {
                    bail!(
                        "no daemon answers on {} and `daemon.autoStart` is off: start it with \
                         `frank daemon start`",
                        paths.socket().display()
                    );
                }
                let Started { pid, socket, .. } = runtime
                    .start_daemon(&paths, &limits, timeout)
                    .await
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                started = Some(format!("daemon ready pid {pid} {}", socket.display()));
            }
            Ok(started)
        }
        .await;
        let started = started?;
        let target = match &fork {
            Some((id, _)) => OpenTarget::Id { id: id.clone() },
            None => target_of(flags, runtime.as_ref()),
        };
        let open = OpenRequest {
            cwd: cwd.to_path_buf(),
            max_bytes: None,
            target,
            session_dir: match &fork {
                Some((_, dir)) => Some(dir.clone()),
                None => flags.session_dir.map(PathBuf::from),
            },
            session_id: flags.session_id.map(str::to_owned),
            no_session: flags.no_session,
            model: model.map(str::to_owned),
            trust: trust_override,
            thinking,
            approval_mode: flags.overrides.approval_mode,
            name: flags.name.map(str::to_owned),
            profile: frank_settings::profile_override(),
            interactive: true,
            enabled_models: flags.overrides.enabled_models.clone(),
            no_context_files: flags.overrides.no_context_files,
            no_skills: flags.overrides.no_skills,
            no_prompt_templates: flags.overrides.no_prompt_templates,
            no_themes: flags.overrides.no_themes,
            no_extensions: flags.overrides.no_extensions,
            no_mcp: flags.overrides.no_mcp,
            offline: flags.overrides.offline,
            mcp_servers: Vec::new(),
            build: None,
        };
        let socket = paths.socket();
        Ok(Self {
            socket,
            open: Some(open),
            outside: None,
            started,
            fork_copy,
            relaunch: Relaunch {
                paths,
                limits,
                timeout,
                auto_start: daemon.auto_start,
                runtime,
            },
        })
    }

    /// Resolves a chat whose session runs inside this process. No daemon is probed, started or
    /// needed for it, so a dead daemon does not stop it. The session selectors open here as they do
    /// on the daemon: `--session PATH` or `--session <id>` (an id is an exact header id or a unique
    /// prefix, refused when none matches), `--session-id <id>` (the session with that exact id, or a
    /// new one created with it), and `-c` (the newest root session, or a new one when none exists).
    /// The runtime opener takes each of those under the session's lifetime write lease before it
    /// opens the file for writing, so a second writer is refused. `--fork` alone stays refused: it
    /// copies a session into a new file for a daemon open, which an outside chat does not make.
    async fn resolve_outside(
        env: &ChatEnv,
        runtime: Arc<dyn ChatRuntime>,
        cwd: &Path,
        model: Option<&str>,
        thinking: Option<ThinkingLevel>,
        trust_override: Option<bool>,
        flags: &OpenFlags<'_>,
    ) -> Result<Self> {
        let settings = &env.settings;
        let agent_dir = env.agent_dir.as_path();
        let daemon: &DaemonSettings = settings.get::<DaemonSettings>();
        let paths = DaemonPaths::resolve(&daemon.dir, agent_dir)
            .map_err(|error| anyhow::anyhow!("daemon.dir: {error}"))?;
        if flags.fork.is_some() {
            bail!("`--fork` is not available with `chat.placement = outside`: set `chat.placement` to `daemon` to fork");
        }
        let session = runtime
            .open_outside(env, cwd, model, thinking, trust_override, flags)
            .await?;
        let limits = runtime.daemon_limits(settings, agent_dir);
        let timeout = Duration::from_millis(daemon.start_timeout_ms);
        let socket = paths.socket();
        Ok(Self {
            socket,
            open: None,
            outside: Some(session),
            started: None,
            fork_copy: None,
            relaunch: Relaunch {
                paths,
                limits,
                timeout,
                auto_start: daemon.auto_start,
                runtime,
            },
        })
    }

    /// The line for the daemon this chat started, once.
    pub fn take_started(&mut self) -> Option<String> {
        self.started.take()
    }

    /// The socket the chat talks to.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Reports the client's build sha on the `open` this target sends, so the daemon knows which
    /// build each attached chat runs.
    pub fn with_open_build(mut self, sha: &'static str) -> Self {
        if let Some(open) = self.open.as_mut() {
            open.build = Some(sha.to_owned());
        }
        self
    }

    /// Opens or attaches the session: on the daemon, or inside this process when the chat runs
    /// outside.
    pub async fn connect(
        self,
        settings: &Settings,
        app: &AppDoc,
        trust_override: Option<bool>,
        builtin: Vec<&'static str>,
        phase: Option<&StartPhase>,
    ) -> Result<RemoteChat> {
        let local = Local::of(settings, app.compaction.chars_per_token, builtin);
        if let Some(session) = self.outside {
            return ChatInner::connect_outside(session, self.socket.clone(), local, trust_override).await;
        }
        let Some(open) = self.open else {
            bail!("the chat has neither an outside session nor a daemon open");
        };
        match ChatInner::connect(
            Connect {
                socket: self.socket.clone(),
                open,
            },
            local,
            trust_override,
            self.fork_copy.as_ref(),
            phase,
        )
        .await
        {
            Ok(chat) => Ok(chat.with_relaunch(self.relaunch)),
            Err(error) => {
                // The daemon refused the open, so it holds no copy: the guard removes it.
                if let (true, Some(copy)) = (not_opened(&error), &self.fork_copy) {
                    copy.discard();
                }
                Err(error.context("opening the chat's session on the daemon"))
            }
        }
    }
}

/// The session the run's flags name. A bare `frank` continues the newest session for the project,
/// so closing the chat and opening it again lands in the same session.
fn target_of(flags: &OpenFlags<'_>, runtime: &dyn ChatRuntime) -> OpenTarget {
    match flags.session {
        Some(path) if runtime.names_session_file(path) => OpenTarget::Path {
            path: PathBuf::from(path),
        },
        Some(id) => OpenTarget::Id { id: id.to_owned() },
        None if flags.session_id.is_some() => OpenTarget::New,
        None => OpenTarget::Continue,
    }
}
