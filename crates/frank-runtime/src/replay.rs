//! Replays one user turn of a saved session: each rep forks the session, moves back to that turn,
//! and sends the prompt again. The source file is only read, and each rep writes its own fork.

use frank_settings::replay::ReplaySettings;
use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow, bail};
use frank_types::{AgentEvent, AssistantContent, Message, StopReason};
use tokio_util::sync::CancellationToken;

use crate::overrides::RunOverrides;
use crate::runtime::setup::{SessionDirs, Setup, id_lookup_dirs, session_dir, session_path};
use crate::runtime::{Chat, SessionFlags};
use frank_session::session::SessionManager;
use frank_lanes::children::LaneSpawner;
use frank_theme::chat_theme;

/// What one `frank replay` runs: the session, the 1-based user turn, and the overrides for it.
#[derive(Debug)]
pub struct ReplayPlan<'a> {
    pub source: &'a str,
    pub at: u32,
    pub model: Option<&'a str>,
    pub reps: Option<u32>,
    pub prompt: Option<&'a str>,
}

/// The reply of one rep, and the fork file it was written to.
#[derive(Debug)]
pub struct Rep {
    pub number: u32,
    pub session: PathBuf,
    pub text: String,
}

/// `Usage` is a bad request that no fork was made for; `Run` is a failure of the run itself.
#[derive(Debug)]
pub enum ReplayError {
    Usage(String),
    Run(anyhow::Error),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(text) => f.write_str(text),
            Self::Run(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for ReplayError {}

struct Fork<'a> {
    model: Option<&'a str>,
    trust: Option<bool>,
    source: &'a str,
    dir: &'a Path,
    turn: &'a str,
    prompt: &'a str,
}

/// Runs `plan.reps` reps, one after another, each on its own fork of the source. The source must
/// be linear up to the replayed turn: an entry that branches off before it could not be replayed
/// from the turn alone, and is refused. A branch after the turn does not matter, because the fork
/// moves to the turn's parent.
pub async fn run(
    plan: &ReplayPlan<'_>,
    trust: Option<bool>,
    spawner: Option<Rc<dyn LaneSpawner>>,
    cancel: &CancellationToken,
) -> Result<Vec<Rep>, ReplayError> {
    let setup = Setup::load(trust).map_err(ReplayError::Run)?;
    let reps = setup
        .loaded
        .settings
        .get::<ReplaySettings>()
        .reps(plan.reps)
        .map_err(|error| ReplayError::Usage(error.to_string()))?;
    let SessionDirs { dir, .. } = session_dir(
        None,
        &setup.app.session_dir_env,
        env::var(&setup.app.session_dir_env).ok().as_deref(),
        setup.loaded.settings.session_dir.as_deref(),
        &setup.cwd,
        &setup.agent_dir.join(&setup.app.sessions_dir_name),
    )
    .map_err(ReplayError::Run)?;
    let folders = id_lookup_dirs(&dir, &setup.cwd);
    let folders: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
    let path = session_path(plan.source, &folders, &setup.cwd)
        .map_err(|error| ReplayError::Usage(format!("{error:#}")))?;
    let session = SessionManager::open_read_only(&path).map_err(|error| {
        ReplayError::Usage(format!("cannot read session {}: {error:#}", path.display()))
    })?;

    let turns = session.user_messages().map_err(ReplayError::Run)?;
    let (turn, turn_text) = plan
        .at
        .checked_sub(1)
        .and_then(|index| turns.get(index as usize))
        .map(|(id, text)| (id.as_str(), text.as_str()))
        .ok_or_else(|| {
            ReplayError::Usage(format!(
                "session {} has no user turn {}",
                path.display(),
                plan.at
            ))
        })?;

    let branch = session.get_branch(Some(turn)).map_err(ReplayError::Run)?;
    let on_path: HashSet<&str> = branch.iter().map(|entry| entry.id()).collect();
    if session
        .entries()
        .map_err(ReplayError::Run)?
        .iter()
        .take_while(|entry| entry.id() != turn)
        .any(|entry| !on_path.contains(entry.id()))
    {
        return Err(ReplayError::Usage(format!(
            "session {} is branched before turn {}, so it cannot be replayed",
            path.display(),
            plan.at
        )));
    }

    let source = path
        .to_str()
        .ok_or_else(|| ReplayError::Run(anyhow!("session path {} is not UTF-8", path.display())))?;
    let before = fs::read(&path)
        .with_context(|| format!("reading session {}", path.display()))
        .map_err(ReplayError::Run)?;
    let fork = Fork {
        model: plan.model,
        trust,
        source,
        dir: &dir,
        turn,
        prompt: plan.prompt.unwrap_or(turn_text),
    };

    let mut out = Vec::with_capacity(reps as usize);
    for number in 1..=reps {
        let rep = rep(&fork, number, spawner.clone(), cancel)
            .await
            .map_err(ReplayError::Run)?;
        out.push(rep);
    }

    let after = fs::read(&path)
        .with_context(|| format!("reading session {}", path.display()))
        .map_err(ReplayError::Run)?;
    if after != before {
        return Err(ReplayError::Run(anyhow!(
            "session {} changed during the replay; its reps are not returned",
            path.display()
        )));
    }
    Ok(out)
}

async fn rep(
    fork: &Fork<'_>,
    number: u32,
    spawner: Option<Rc<dyn LaneSpawner>>,
    cancel: &CancellationToken,
) -> Result<Rep> {
    let overrides = RunOverrides::default();
    let flags = SessionFlags {
        no_session: false,
        continue_session: false,
        session: None,
        fork: Some(fork.source),
        session_id: None,
        claimed: None, name: None, session_dir: Some(fork.dir), overrides: &overrides, lease_session: false,
    };
    let chat = Chat::new(
        fork.model,
        None,
        fork.trust,
        &flags,
        None,
        None,
        chat_theme::default_task_look()?,
    )
    .await?;
    if let Some(spawner) = spawner {
        chat.set_lane_spawner(spawner);
    }
    let outcome = converse(&chat, fork, cancel).await;
    chat.close().await;
    let (session, text) = outcome?;
    Ok(Rep {
        number,
        session,
        text,
    })
}

async fn converse(
    chat: &Chat,
    fork: &Fork<'_>,
    cancel: &CancellationToken,
) -> Result<(PathBuf, String)> {
    chat.move_to(fork.turn)?;
    let session = chat
        .session_file()
        .context("the replay fork saves to no session file")?;
    let mut produced = Vec::new();
    let failed = chat
        .send(fork.prompt, cancel, &mut |event: AgentEvent| {
            if let AgentEvent::AgentEnd { messages } = &event {
                produced.clone_from(messages);
            }
        })
        .await?;
    if let Some(failed) = failed {
        eprintln!("frank: warning: {failed}");
    }
    let Some(Message::Assistant(reply)) = produced.last() else {
        bail!("the model produced no reply");
    };
    if !matches!(reply.stop_reason, StopReason::Stop | StopReason::Pause | StopReason::ToolUse) {
        bail!(
            "the reply did not finish ({:?}): {}",
            reply.stop_reason,
            reply.error_message.as_deref().unwrap_or("no error message")
        );
    }
    let text = reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok((session, text))
}
