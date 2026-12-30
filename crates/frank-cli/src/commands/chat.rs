//! The `ChatRuntime` the bare `frank` chat calls. Each method answers with the function that already
//! serves the same job in the daemon and runtime crates; the chat crate names only the trait.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::daemon_port::CliDaemon;
use anyhow::Context as _;
use frank_chat::env::{ChatEnv, ChatRuntime, ForkCopy, OpenFlags, OutsideHandle, Started};
use frank_daemon_control::{daemon_spawn, limits};
use frank_headless::daemon_port::DaemonPort;
use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_rpc::protocol::DaemonStatus;
use frank_runtime::overrides::RunOverrides;
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup;
use frank_settings::Settings;
use frank_types::ThinkingLevel;

/// The chat's runtime and daemon seam, passed to `frank_chat::run_chat`.
pub(crate) struct CliChat;

impl ChatRuntime for CliChat {
    fn fork_for_daemon(
        &self,
        flag_dir: Option<PathBuf>,
        env_name: String,
        settings_dir: Option<String>,
        cwd: PathBuf,
        sessions_root: PathBuf,
        fork: String,
    ) -> anyhow::Result<ForkCopy> {
        let copy = setup::fork_for_daemon(
            flag_dir,
            env_name,
            settings_dir,
            cwd,
            sessions_root,
            fork,
        )?;
        Ok(ForkCopy {
            id: copy.id,
            dir: copy.dir,
            copy: copy.copy,
        })
    }

    fn names_session_file(&self, target: &str) -> bool {
        setup::names_session_file(target)
    }

    fn daemon_limits(&self, all: &Settings, agent_dir: &Path) -> Limits {
        limits::limits(all, agent_dir)
    }

    fn read_change_note(&self, daemon_dir: &Path) -> Option<String> {
        frank_update::update::read_change_note(daemon_dir)
    }

    fn start_due(&self, status: Option<&DaemonStatus>) -> bool {
        daemon_spawn::start_due(status)
    }

    fn probe<'a>(
        &'a self,
        socket: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Option<DaemonStatus>> + Send + 'a>> {
        Box::pin(daemon_spawn::probe(socket))
    }

    fn start_daemon<'a>(
        &'a self,
        paths: &'a DaemonPaths,
        limits: &'a Limits,
        wait: Duration,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Started>> + Send + 'a>> {
        Box::pin(async move {
            let started = daemon_spawn::start_for_client(paths, limits, wait).await?;
            Ok(Started {
                pid: started.pid,
                socket: started.socket,
            })
        })
    }

    fn open_outside<'a>(
        &'a self,
        _env: &'a ChatEnv,
        cwd: &'a Path,
        model: Option<&'a str>,
        thinking: Option<ThinkingLevel>,
        trust_override: Option<bool>,
        flags: &'a OpenFlags<'a>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<OutsideHandle>> + 'a>> {
        Box::pin(async move {
            let overrides = RunOverrides {
                thinking,
                plan: flags.overrides.plan,
                advisor: flags.overrides.advisor,
                approval_mode: flags.overrides.approval_mode,
                enabled_models: flags.overrides.enabled_models.clone(),
                no_context_files: flags.overrides.no_context_files,
                no_skills: flags.overrides.no_skills,
                no_prompt_templates: flags.overrides.no_prompt_templates,
                no_themes: flags.overrides.no_themes,
                no_extensions: flags.overrides.no_extensions,
                no_mcp: flags.overrides.no_mcp,
                offline: flags.overrides.offline,
                ..RunOverrides::default()
            };
            let session = SessionFlags {
                no_session: flags.no_session,
                // `-c` passes through: the runtime opener resolves the newest root session under
                // the lifetime lease (`lease_session: true` below), as it resolves `--session` by
                // path or id and `--session-id` by exact id. It was forced off here, so an outside
                // `-c` silently opened a fresh session instead of the newest one.
                continue_session: flags.continue_session,
                session: flags.session,
                fork: flags.fork,
                session_id: flags.session_id,
                claimed: None,
                lease_session: true,
                name: flags.name,
                session_dir: flags.session_dir,
                overrides: &overrides,
            };
            let daemon: Arc<dyn DaemonPort> = Arc::new(CliDaemon);
            let chat =
                frank_headless::run::outside_session(cwd, model, trust_override, &session, &daemon)
                    .await?;
            let chat = Rc::into_inner(chat).context("the outside session has another holder")?;
            let outside: OutsideHandle = Rc::new(RefCell::new(chat));
            Ok(outside)
        })
    }
}
