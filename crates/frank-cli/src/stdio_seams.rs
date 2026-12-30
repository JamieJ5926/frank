//! The binary's implementations of the seam traits the stdio and MCP adapters are driven through.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use frank_headless::daemon_port::DaemonPort;
use frank_lanes::children::LaneSpawner;
use frank_mcp_commands::mcp_login::SignInPage;
use frank_rpc::daemon::DaemonPaths;
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_stdio::acp::DaemonDial;
use frank_stdio::mcp_serve::{HeldPrompt, PromptDaemon};
use frank_types::AgentEvent;
use tokio_util::sync::CancellationToken;

use crate::daemon_port::CliDaemon;

// Source: cd5a1377ec8:crates/frank-modes/src/chat/daemon_target.rs (the autoStart refusal, lines 88-97)

/// The daemon a stdio session dials: the socket of a running daemon, or a started one.
pub(crate) struct CliDaemonDial;

impl DaemonDial for CliDaemonDial {
    fn socket<'a>(
        &'a self,
        cwd: &'a Path,
        _model: Option<&'a str>,
        trust_override: Option<bool>,
        _flags: &'a SessionFlags<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<PathBuf>> + 'a>> {
        Box::pin(async move {
            let setup = Setup::load_in(cwd.to_path_buf(), trust_override)?;
            let global = setup.global_only.settings.get::<DaemonSettings>();
            let paths = DaemonPaths::resolve(&global.dir, &setup.agent_dir)?;
            if frank_daemon_control::daemon_spawn::probe(&paths.socket())
                .await
                .is_some()
            {
                return Ok(paths.socket());
            }
            if !global.auto_start {
                bail!(
                    "no daemon answers on {} and `daemon.autoStart` is off: start it with \
                     `frank daemon start`",
                    paths.socket().display()
                );
            }
            let limits = CliDaemon.limits(&setup.global_only.settings, &setup.agent_dir);
            CliDaemon
                .start(
                    &paths,
                    &limits,
                    Duration::from_millis(global.start_timeout_ms),
                )
                .await
                .map_err(|error| anyhow!("{error}"))?;
            Ok(paths.socket())
        })
    }
}

/// The daemon side of the `prompt` tool of `frank mcp serve`.
pub(crate) struct CliPromptDaemon;

/// A session the daemon holds, driven by the `prompt` tool.
struct CliHeldPrompt(frank_headless::held::Held);

impl HeldPrompt for CliHeldPrompt {
    fn prompt<'a>(
        &'a self,
        text: &'a str,
        cancel: &'a CancellationToken,
        on_event: &'a mut dyn FnMut(AgentEvent),
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + 'a>> {
        Box::pin(self.0.prompt(text, Vec::new(), cancel, on_event))
    }

    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    fn reconnect<'a>(
        &'a self,
        trust_override: Option<bool>,
        flags: &'a SessionFlags<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Box<dyn HeldPrompt>>>> + 'a>> {
        Box::pin(async move {
            let held = self.0.reconnect(trust_override, flags, &CliDaemon).await?;
            Ok(held.map(|held| Box::new(CliHeldPrompt(held)) as Box<dyn HeldPrompt>))
        })
    }
}

impl PromptDaemon for CliPromptDaemon {
    fn connect<'a>(
        &'a self,
        trust_override: Option<bool>,
        flags: &'a SessionFlags<'a>,
        cancel: &'a CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Box<dyn HeldPrompt>>>> + 'a>> {
        Box::pin(async move {
            let held = frank_headless::held::connect_until(
                cancel,
                None,
                None,
                trust_override,
                flags,
                &CliDaemon,
            )
            .await?;
            Ok(held.map(|held| Box::new(CliHeldPrompt(held)) as Box<dyn HeldPrompt>))
        })
    }

    fn lane_spawner(&self, trust_override: Option<bool>) -> Result<Rc<dyn LaneSpawner>, String> {
        let daemon: Arc<dyn DaemonPort> = Arc::new(CliDaemon);
        frank_headless::run::lane_spawner(trust_override, &daemon)
    }
}

/// The sign-in page `frank mcp login` prints and opens in the browser.
pub(crate) struct CliSignInPage;

impl SignInPage for CliSignInPage {
    fn url_notice(&self, url: &str) -> String {
        // Source: cd5a1377ec8:crates/frank-modes/src/login.rs (url_notice, lines 249-251)
        format!("Open this URL to sign in:\n{url}")
    }

    fn open_in_browser(&self, url: &str) -> Option<String> {
        // Source: cd5a1377ec8:crates/frank-modes/src/login.rs (open_in_browser, lines 386-399)
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        match Command::new(program).arg(url).status() {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!(
                "frank: {program} could not open the sign-in page: {status}"
            )),
            Err(error) => Some(format!("frank: running {program}: {error}")),
        }
    }
}
