//! The probe request a provider outage sends: one minimal model call on a paused provider's
//! row, so the daemon learns the credit is back without reviving a lane into a dead provider.
//! The daemon owns the outage state and the revive; this module owns only the request.

use std::path::Path;

use crate::accounts;
use anyhow::{Result, bail};
use frank_ai::accounts::{CooldownPolicy, Route};
use frank_ai::cache::{CacheOptions, CacheRetention};
use frank_ai::catalog::{self, clamp_level, supported_levels};
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_ai::stream::{StreamOptions, ThinkingBudgets};
use frank_types::{
    AssistantContent, Context, Ledger, Message, Purpose, StopReason, ThinkingLevel, UserMessage,
    UserMessageContent, now_ms,
};
use tokio_util::sync::CancellationToken;

/// The one user message a probe request carries.
const PROBE_PROMPT: &str = "Reply with ok.";

/// Sends `prompt` on the route `selector` takes under `agent_dir`, and answers the text of the reply.
/// The route supplies the account, so a row that draws its key from accounts is asked with its login,
/// as a lane is. `thinking` is the settings default level: the request is clamped to the row's levels.
/// Any provider error fails here. `disabled` is `disabledProviders`.
#[allow(clippy::too_many_arguments)]
pub async fn ask(
    selector: &str,
    prompt: &str,
    agent_dir: &Path,
    auth_dir: Option<&Path>,
    policy: CooldownPolicy,
    disabled: &[String],
    thinking: ThinkingLevel,
    idle_ms: u64,
    stream_event_max_bytes: usize,
) -> Result<String> {
    answer(
        row_route(selector, agent_dir, auth_dir, policy, disabled)?,
        prompt,
        thinking,
        idle_ms,
        stream_event_max_bytes,
    )
    .await
}

/// The route of the row `selector` names under `agent_dir`, its accounts unrotated.
fn row_route(
    selector: &str,
    agent_dir: &Path,
    auth_dir: Option<&Path>,
    policy: CooldownPolicy,
    disabled: &[String],
) -> Result<Route> {
    let model = catalog::find(selector, agent_dir)?;
    let loaded = accounts::load(agent_dir, auth_dir)?;
    accounts::route_for_row(&model, &loaded.file, agent_dir, None, policy, disabled)
}

/// Repicks the account `route` starts on, then sends `prompt` once on it and answers the reply's text.
/// The send is `stream::probe`: even a spent account is sent it, and a reply ends its mark.
async fn answer(
    mut route: Route,
    prompt: &str,
    thinking: ThinkingLevel,
    idle_ms: u64,
    stream_event_max_bytes: usize,
) -> Result<String> {
    route.repick();
    route.settle_credential().await?;
    let (row, account) = route.current();
    let level = clamp_level(thinking, &supported_levels(row));
    let context = Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage {
            content: UserMessageContent::Text(prompt.to_owned()),
            timestamp: now_ms(),
        })],
        tools: None,
        ..Default::default()
    };
    let mut calls = Vec::new();
    let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
    let reply = frank_ai::stream::probe(
        Endpoint { row, account },
        StreamOptions {
            cache: CacheOptions {
                retention: Some(CacheRetention::None),
                message_window: 0,
            },
            idle: IdleTimeout::from_millis(idle_ms),
            stream_event_max_bytes,
            thinking: ThinkingBudgets::default(),
            json_object: false,
            fast_mode: false,
        },
        &context,
        level,
        &CancellationToken::new(),
        &mut ledger,
        &mut |_| {},
    )
    .await?;
    if matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
        bail!(
            "probe failed: {}",
            reply.error_message.as_deref().unwrap_or("cancelled")
        );
    }
    Ok(reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect())
}

/// Sends the outage probe on `selector`: one request, on the account at offset `account` of the row's
/// rotation. The rotation covers every account of the row, not only its stored logins, so a recovered
/// keychain login or saved key behind refused logins is probed too. The probe is sent even to an
/// account marked spent, and a reply ends that mark. The daemon passes the next offset on each due
/// probe (`Outages::take_due`). The daemon decides which errors are still an outage
/// (`revive::probe_answered`). `disabled` is `disabledProviders`.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    selector: &str,
    agent_dir: &Path,
    auth_dir: Option<&Path>,
    policy: CooldownPolicy,
    disabled: &[String],
    thinking: ThinkingLevel,
    idle_ms: u64,
    stream_event_max_bytes: usize,
    account: usize,
) -> Result<()> {
    let mut route = row_route(selector, agent_dir, auth_dir, policy, disabled)?;
    for step in &mut route.steps {
        // A ranked step rotates over its stored logins only; a probe rotates over all of its accounts.
        step.logins = 0;
    }
    answer(
        route.rotated(account),
        PROBE_PROMPT,
        thinking,
        idle_ms,
        stream_event_max_bytes,
    )
    .await?;
    Ok(())
}
