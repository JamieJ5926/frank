use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
use frank_runtime::replay::{ReplayError, ReplayPlan};
use frank_runtime::runtime::setup::{Setup, session_dir};
pub use frank_session::session::import::{ImportSource, Imported};
use tokio_util::sync::CancellationToken;

use crate::daemon_port::DaemonPort;

pub async fn replay(
    session: &str,
    at: u32,
    model: Option<&str>,
    n: Option<u32>,
    prompt: Option<&str>,
    trust: Option<bool>,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<ExitCode> {
    // A replayed turn can call `task`, `edit`, `ask` or memory, and each starts a local task with
    // `spawn_local`, which needs a LocalSet. `run_local` in frank-cli gives the chat one; this does too.
    tokio::task::LocalSet::new()
        .run_until(Box::pin(async move {
            let plan = ReplayPlan {
                source: session,
                at,
                model,
                reps: n,
                prompt,
            };
            let cancel = CancellationToken::new();
            let spawner = crate::run::lane_spawner(trust, daemon).ok();
            match frank_runtime::replay::run(&plan, trust, spawner, &cancel).await {
                Ok(reps) => {
                    for rep in reps {
                        println!("rep {} {}", rep.number, rep.session.display());
                        println!("{}", rep.text);
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Err(ReplayError::Usage(message)) => {
                    eprintln!("frank: {message}");
                    Ok(ExitCode::from(2))
                }
                Err(ReplayError::Run(error)) => Err(error),
            }
        }))
        .await
}

pub fn import(file: &Path, source: ImportSource, trust: Option<bool>) -> Result<()> {
    println!("{}", import_line(&import_file(file, source, trust)?));
    Ok(())
}

/// Imports `file` as a new session in the session directory and returns it.
pub fn import_file(file: &Path, source: ImportSource, trust: Option<bool>) -> Result<Imported> {
    let setup = Setup::load(trust)?;
    let dirs = session_dir(
        None,
        &setup.app.session_dir_env,
        env::var(&setup.app.session_dir_env).ok().as_deref(),
        setup.loaded.settings.session_dir.as_deref(),
        &setup.cwd,
        &setup.agent_dir.join(&setup.app.sessions_dir_name),
    )?;
    frank_session::session::import::from_file(file, &dirs.dir, source)
}

/// The result line of an import: the message count, what was dropped, and the new session file.
pub fn import_line(imported: &Imported) -> String {
    let noun = if imported.messages == 1 {
        "message"
    } else {
        "messages"
    };
    let dropped = &imported.dropped;
    let tail = if dropped.total() == 0 {
        String::new()
    } else {
        let kinds: Vec<String> = dropped
            .kinds()
            .map(|(kind, count)| {
                if count == 1 {
                    kind.to_owned()
                } else {
                    format!("{kind} {count}")
                }
            })
            .collect();
        format!(", dropped {} ({})", dropped.total(), kinds.join(", "))
    };
    format!(
        "imported {} {noun} into {}{tail}",
        imported.messages,
        imported.path.display()
    )
}
