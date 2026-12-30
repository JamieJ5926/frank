//! The model-call seam (L1): the stream one turn calls for an assistant reply, and the two
//! questions it answers when a call fails.
//!
//! It is not part of the tool contract: `advance` names the provider's retry error, so the trait
//! lives with the agent rather than in `types`.

use anyhow::Result;

use frank_tool_trait::types::BoxFuture;
use frank_types::{AssistantMessage, AssistantMessageEvent, Context, Ledger, ThinkingLevel};
use tokio_util::sync::CancellationToken;

/// One model call: stream the assistant reply for `context`, reporting each event as it
/// arrives, and return the final message. Errors are setup failures (the credential, the
/// request); a failure after the stream opens is a `StopReason` on the returned message.
pub trait StreamFn {
    fn stream<'a>(
        &'a self,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>>;

    /// Called when a model call failed, before or after content was shown. `retries_spent` is true
    /// when the retry policy has no attempt left. Returns true when the stream moved to another
    /// account or chain step, so the loop sends the call again; after content was shown, the loop
    /// continues from the text already shown on the new route. A stream with one route keeps the
    /// default and never moves.
    fn advance(&self, _failure: &frank_ai::retry::ProviderError, _retries_spent: bool) -> bool {
        false
    }

    /// Called once before each model call, so a route forgets the accounts the previous call tried.
    /// A stream with one route keeps the default.
    fn begin_call(&self) {}

    /// The rest of an account's Retry-After hold before the next request may be sent. A
    /// stream with no account holds keeps the default.
    fn send_hold(&self) -> Option<std::time::Duration> {
        None
    }
}

/// Where a model call waits while the host cannot reach its provider. The loop asks it once the retry
/// policy is spent on a dropped network; the daemon implements it on its provider outage
/// (`frank-daemon::lanes::outage`), so the wait is one more lane on the probe that outage already sends.
pub trait OutageWait {
    /// Resolves once a probe of the provider that `model` (a `provider/id` selector) runs on has
    /// answered. A future dropped before then withdraws the wait.
    fn until_answered<'a>(&'a self, model: &'a str) -> BoxFuture<'a, ()>;
}
