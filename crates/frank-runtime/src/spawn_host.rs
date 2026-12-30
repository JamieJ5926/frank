//! The run-setup seam a spawned lane reads, implemented by the current `Generation`. Each method
//! answers from the generation's `Setup` or its own fields, as the old `Setup` and `Generation`
//! accessors did.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_ai::catalog::ModelRow;
use frank_config::app::AppDoc;
use frank_judge::Judge;
use frank_loader::models::Resolved;
use frank_loader::playbook::PlaybookFile;
use frank_loader::skills::Skill;
use frank_loader::{Seat, Seats};
use frank_settings::Settings;
use frank_settings::decision::DecisionSettings;
use frank_settings::secrets::SecretsSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::task::TaskSettings;
use frank_tool_api::api::ReadScope;
use frank_tool_api::dispatch::{Catalog, ToolFilter};
use frank_tool_trait::types::BoxFuture;
use frank_tools_lanes::msg::AgentState;
use frank_tools_lanes::spawn_host::{ProjectLookup, SpawnHost};
use frank_types::ToolName;

use crate::generation::Generation;
use crate::runtime::{child, open_backend, open_hub, project_playbooks, setup};
use crate::tool_table;

impl SpawnHost for Generation {
    fn settings(&self) -> &Settings {
        &self.setup.loaded.settings
    }

    fn app(&self) -> &AppDoc {
        &self.setup.app
    }

    fn cwd(&self) -> &Path {
        &self.setup.cwd
    }

    fn project_trusted(&self) -> bool {
        self.setup.trusted
    }

    fn agent_dir(&self) -> &Path {
        &self.setup.agent_dir
    }

    fn skills(&self) -> &[Skill] {
        &self.skills
    }

    fn seed(&self) -> &Path {
        self.setup.seed()
    }

    fn profile_override(&self) -> Option<&str> {
        self.setup.profile_override.as_deref()
    }

    fn playbooks(&self) -> &[PlaybookFile] {
        &self.playbooks
    }

    fn project_lookup(&self) -> ProjectLookup {
        project_playbooks::lookup
    }

    fn find_model(&self, id: &str) -> Result<ModelRow> {
        self.catalog.find(id)
    }

    fn task_check_inputs(self: Arc<Self>) -> BoxFuture<'static, (Arc<Seats>, TaskSettings)> {
        Box::pin(async move {
            // The stamp walk and the reload are file reads: off the daemon's one runtime thread.
            match tokio::task::spawn_blocking(move || Generation::task_check_inputs(&self)).await {
                Ok(inputs) => inputs,
                Err(error) => std::panic::resume_unwind(error.into_panic()),
            }
        })
    }

    fn for_child(self: Arc<Self>, cwd: PathBuf, profile: Option<String>) -> BoxFuture<'static, Result<Arc<dyn SpawnHost>>> {
        Box::pin(async move {
            let same_profile = profile
                .as_deref()
                .is_none_or(|name| Some(name) == self.setup.profile_override.as_deref());
            if cwd == self.setup.cwd && same_profile {
                let host: Arc<dyn SpawnHost> = self;
                return Ok(host);
            }
            let pin = profile.clone().or_else(|| self.setup.profile_override.clone());
            // Reading the folder's settings and resources is file reads: off the daemon's one runtime thread.
            let generation = match tokio::task::spawn_blocking(move || -> Result<Generation> {
                let mut setup = setup::Setup::load_in(cwd, None)?;
                if let Some(name) = &profile {
                    let profiles = setup.profiles();
                    let configured: Vec<String> = profiles.names().map(str::to_owned).collect();
                    if !configured.iter().any(|known| known == name) {
                        if let Some(error) = profiles.error(name) {
                            anyhow::bail!("{error}");
                        }
                        anyhow::bail!("unknown setup \"{name}\"; configured setups: {}", configured.join(", "));
                    }
                }
                setup.override_profile(pin)?;
                Generation::load(Arc::new(setup))
            })
            .await
            {
                Ok(generation) => generation?,
                Err(error) => std::panic::resume_unwind(error.into_panic()),
            };
            let host: Arc<dyn SpawnHost> = Arc::new(generation);
            Ok(host)
        })
    }

    fn seats(&self) -> &Seats {
        &self.seats
    }

    fn catalog(&self) -> Catalog {
        tool_table::catalog()
    }

    fn resolve_tool_names(&self, names: &[String]) -> Result<Vec<ToolName>> {
        setup::resolve_tool_names(names)
    }

    fn tool_filter(&self) -> Result<Arc<ToolFilter>> {
        setup::tool_filter(&self.setup, &Default::default())
    }

    fn tool_gate(&self) -> Result<(Arc<ToolFilter>, Arc<ReadScope>)> {
        setup::tool_gate(&self.setup, &Default::default())
    }

    fn launch_models(&self, seat: &Seat) -> Resolved {
        child::launch_models(seat, None, self)
    }

    fn print_warnings(&self, warnings: &[String]) {
        setup::print_warnings(warnings)
    }

    /// The landing hook: when `task.readyNotify` names a recipient and a writing child's result
    /// opens `READY <sha>` with a `Final` claim, the recipient gets one hub message,
    /// `READY <branch> <sha> lane=<lane> parent=<parent>` (branch `frank/lane/<lane>`). Empty
    /// `task.readyNotify` sends nothing, and nothing lands here: the child's result text is left as
    /// it is. A send the hub refuses or leaves undelivered is logged once.
    fn land_lane<'a>(
        &'a self,
        finished: &'a mut String,
        _goal: &'a str,
        _timeout: Duration,
        lane: &'a str,
        parent: Option<&'a str>,
        write: bool,
        final_claim: bool,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let settings = &self.setup.loaded.settings;
            let to = settings.get::<TaskSettings>().ready_notify.clone();
            if to.is_empty() || !final_claim {
                return;
            }
            let Some(sha) = frank_archive::claim_check::landing_claim(finished.as_str(), write) else {
                return;
            };
            let hub = match open_hub(settings, &self.setup.agent_dir, &self.setup.cwd) {
                Ok(Some(hub)) => hub,
                Ok(None) => return,
                Err(error) => {
                    eprintln!("frank: warning: task.readyNotify to {to}: opening the hub failed: {error:#}");
                    return;
                }
            };
            // `Hub::send` checks the sender is live: `check_live_agent` fails an unregistered id
            // with `unknown agent: <id>` and a parked one with `agent has finished: <id>`. The
            // finished child's hub row is parked by its settle, and a task child's hub id is its
            // child id, not its lane id, so the sender is the parent lane when the hub holds it
            // live, else the hub's root, which `open_hub` registers.
            let live = |id: &str| hub.agent(id).is_some_and(|row| row.state != AgentState::Parked);
            let from = match parent.filter(|parent| live(*parent)) {
                Some(parent) => parent.to_owned(),
                None if live(lane) => lane.to_owned(),
                None => hub.root(),
            };
            let branch = format!("frank/lane/{lane}");
            let parent = parent.unwrap_or("none");
            // `parent=none` when the chat is the root's.
            let text = format!("READY {branch} {sha} lane={lane} parent={parent}");
            // The send syncs the inbox, so it runs off the daemon loop a lane's chat turns on.
            let sent = tokio::task::spawn_blocking(move || match hub.send(&from, &to, &text, None, false) {
                Err(reason) => {
                    eprintln!("frank: warning: task.readyNotify to {to} from {from}: {reason}")
                }
                Ok(receipts) => {
                    if let Some(receipt) = receipts.iter().find(|receipt| !receipt.delivered) {
                        let reason = receipt.reason.as_deref().unwrap_or("not delivered");
                        eprintln!(
                            "frank: warning: task.readyNotify to {to} from {from}: {reason}"
                        );
                    }
                }
            })
            .await;
            if let Err(error) = sent {
                eprintln!("frank: warning: task.readyNotify send task failed: {error}");
            }
        })
    }

    fn open_judge(&self) -> anyhow::Result<Box<dyn Judge>> {
        let judge = self.setup.loaded.settings.get::<JudgeSettings>();
        let decision = self.setup.loaded.settings.get::<DecisionSettings>();
        let secrets = self.setup.loaded.settings.get::<SecretsSettings>();
        open_backend(
            decision,
            secrets,
            self.setup.loaded.settings.get::<frank_settings::session_search::SessionSearchSettings>(),
            &self.setup.agent_dir,
            &self.setup.cwd,
            self.setup.loaded.settings.http_stream_event_max_bytes,
            Duration::from_secs(judge.timeout_secs),
        )
        .map(|backend| Box::new(backend) as Box<dyn Judge>)
    }
}
