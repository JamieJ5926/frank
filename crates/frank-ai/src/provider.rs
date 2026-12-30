//! The provider interface: one implementation per wire protocol, the `api` a catalog row names.
//!
//! The provider's one entry point is `stream`. The abort signal is passed as the `cancel` argument.

use std::pin::Pin;

use anyhow::Result;
use frank_types::{AssistantMessage, AssistantMessageEvent, Context, Ledger, ThinkingLevel};
use tokio_util::sync::CancellationToken;

use crate::accounts::AccountRow;
use crate::catalog::ModelRow;
use crate::stream::StreamOptions;

/// A boxed future that borrows for `'a`. Not `Send`: a provider holds the `&mut dyn FnMut` event
/// sink across awaits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// The credentials one request draws on: the catalog row, and the labeled account when the call
/// names one. With no account, the key comes from the row's own credential command.
#[derive(Clone, Copy)]
pub struct Endpoint<'a> {
    pub row: &'a ModelRow,
    pub account: Option<&'a AccountRow>,
}

/// One wire protocol. `Send + Sync` because the registry holding it is a process-wide static.
pub trait Provider: Send + Sync {
    /// Streams one reply for the endpoint's row and returns its final message. The key comes from
    /// the endpoint's account when one is named, else from the row's credential command. Each event
    /// goes to `on_event` as it happens: `start`, the block events, then `done` or `error`.
    /// Every HTTP send appends one `Call` to `ledger`, including a send that failed before any content.
    ///
    /// An `Err` comes before any content: a setup failure, such as a failing credential command, a
    /// transport failure, a response-header timeout, a non-2xx response, or a stream error frame before
    /// its first content block. The transport and status failures are a typed `retry::ProviderError`,
    /// which `retry` uses to decide whether to try again. Every failure after content ends the reply
    /// instead: it emits an `error` event and returns the partial message with an `Error` or `Aborted`
    /// stop reason.
    ///
    /// `options.idle` bounds each wait for the next body chunk.
    // The contract's argument list; the ledger rides with the send it records.
    #[allow(clippy::too_many_arguments)]
    fn stream<'a>(
        &'a self,
        endpoint: Endpoint<'a>,
        options: StreamOptions,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>>;
}
