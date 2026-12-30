//! The json mode: the session header, then every agent event, one JSON line each.
//!
//! Source: pi `packages/coding-agent/src/modes/print-mode.ts@746d995`, json branch, which writes the
//! session header line first (`print-mode.ts:117-121`). Each message is its own turn in the same
//! session. The direct path gets the header from `Chat::session_header` through `prompt`'s
//! `on_header`; the held path gets it from the daemon's attach reply.

use std::cell::RefCell;
use std::io::{self, Write as _};
use std::sync::Arc;

use anyhow::{Result, bail};
use frank_rpc::jsonl::write_record;
use frank_runtime::runtime::{SessionFlags, prompt};
use frank_session::session::SessionHeader;
use frank_types::AgentEvent;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::daemon_port::DaemonPort;
use crate::held::Held;

/// Sends each of `messages` as its own turn and writes the session header, then every agent event,
/// as one JSON line on stdout. A closed stdout stops the run and exits 0. Another write error, or an
/// `Err` from the run, fails the mode. A reply that stopped on an error or the output limit still
/// exits 0, because its events already carry the reason. A cancel during the attach wait also exits
/// 0, with the reason on stderr.
pub async fn run_json_mode(
    messages: &[String],
    images: Vec<frank_types::ImageContent>,
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    cancel: &CancellationToken,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<()> {
    let token = cancel.child_token();
    let failure = RefCell::new(None);
    let run = match crate::held::connect_until(
        &token,
        model,
        account,
        trust_override,
        flags,
        daemon.as_ref(),
    )
    .await
    {
        Ok(Some(held)) => held_turns(&held, messages, images, &token, &failure).await,
        Ok(None) => {
            direct_turns(
                messages,
                images,
                model,
                account,
                trust_override,
                flags,
                &token,
                &failure,
                daemon,
            )
            .await
        }
        Err(error) if token.is_cancelled() => {
            // Written to the stream, not `eprintln!`, which panics when a hung-up tty refuses it.
            let _ = writeln!(std::io::stderr(), "frank: {error:#}");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    match failure.into_inner() {
        Some(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Some(error) => Err(error.into()),
        None => run,
    }
}

async fn held_turns(
    held: &Held,
    messages: &[String],
    mut images: Vec<frank_types::ImageContent>,
    token: &CancellationToken,
    failure: &RefCell<Option<io::Error>>,
) -> Result<()> {
    if let Some(header) = held.header() {
        emit(failure, token, header);
    }
    if let Some(line) = held.check_messages(messages).await? {
        bail!("{line}");
    }
    for message in messages {
        if token.is_cancelled() {
            break;
        }
        let turn_error = held
            .prompt(message, std::mem::take(&mut images), token, &mut |event: AgentEvent| {
                emit(failure, token, &event);
            })
            .await?;
        if let Some(error) = turn_error {
            bail!("{error}");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn direct_turns(
    messages: &[String],
    images: Vec<frank_types::ImageContent>,
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    token: &CancellationToken,
    failure: &RefCell<Option<io::Error>>,
    daemon: &Arc<dyn DaemonPort>,
) -> Result<()> {
    let (_, failed) = prompt(
        model,
        account,
        trust_override,
        flags,
        messages,
        images,
        token,
        &mut |header: &SessionHeader| emit(failure, token, header),
        &mut |event: AgentEvent| emit(failure, token, &event),
        Some(crate::run::lane_spawner(trust_override, daemon).map_err(anyhow::Error::msg)?),
    )
    .await?;
    if let Some(failed) = failed {
        eprintln!("frank: warning: {failed}");
    }
    Ok(())
}

/// Writes one record as a JSON line. A failed write is kept for the mode to report and cancels the
/// run, so no further records are produced.
fn emit<T: Serialize + ?Sized>(
    failure: &RefCell<Option<io::Error>>,
    token: &CancellationToken,
    record: &T,
) {
    if let Err(error) = write_record(&mut io::stdout(), record) {
        failure.borrow_mut().get_or_insert(error);
        token.cancel();
    }
}
