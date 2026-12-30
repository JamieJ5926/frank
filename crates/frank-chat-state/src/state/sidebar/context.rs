//! The session column's Context section: the last completed reply's total tokens against the
//! chat's context window, with the percent the meter fills.

use frank_tui_chat::chat::sidebar::SidebarSection;

use super::super::footer::{context_percent, reply_stats};
use super::super::{Call, ChatState, ContextCounts, TokenFormat, format_tokens};

/// The context used and window counts the footer's context segment and the session column's
/// Context meter both read: the last completed reply's total tokens, or `measured` when that reply
/// reported none, and the chat's window, when both are known and the window is positive.
fn last_context(
    call: Option<&Call>,
    measured: Option<u64>,
    limit: Option<u64>,
    redesign: bool,
) -> Option<(u64, u64)> {
    let total = if redesign {
        call.filter(|call| frank_runtime::runtime::completed_reply(*call))
            .and_then(|call| call.usage.total_tokens)
    } else {
        // The timing floors only shape the rates, not the token count, so any floor gives the same count.
        call
            .and_then(|call| reply_stats(call, 0, 0))
            .and_then(|stats| stats.total_tokens)
    }
    .or(measured);
    total.zip(limit).filter(|(_, limit)| *limit > 0)
}

impl ChatState {
    /// Records the request size `/context` measured, which the Context section falls back to when
    /// the last completed reply reported no total of its own.
    pub fn set_measured_context(&mut self, tokens: Option<u64>) {
        self.measured_context = tokens;
    }

    /// Sets whether the chat draws the redesign, which picks how the context total is read.
    pub fn set_redesign(&mut self, redesign: bool) {
        if self.redesign != redesign {
            self.redesign = redesign;
            self.footer_inputs += 1;
        }
    }

    /// Drops the `/context` figure when a session boundary opens another session, so the Context
    /// section does not show the previous session's request size.
    pub fn clear_measured_context(&mut self) {
        self.measured_context = None;
    }

    /// The Context section when the last completed reply reported a total or `/context` measured
    /// the request, and the chat knows a positive context window; otherwise `None`.
    pub(super) fn context_section(&self) -> Option<SidebarSection<'_>> {
        let (used, limit) = last_context(
            self.last_reply.as_ref(),
            self.measured_context,
            self.ctx_limit,
            self.redesign,
        )?;
        Some(SidebarSection::Context {
            used,
            limit,
            percent: context_percent(used, limit),
        })
    }

    /// The footer's context counts, formatted with `tokens`. The reply-only figure, with no
    /// `/context` fallback: `/context` reads it to tell a provider figure from a measured one.
    pub(in crate::state) fn footer_context(
        &self,
        tokens: &TokenFormat<'_>,
    ) -> Option<ContextCounts> {
        let (used, limit) = last_context(
            self.last_reply.as_ref(),
            None,
            self.ctx_limit,
            self.redesign,
        )?;
        Some(ContextCounts {
            used,
            limit,
            used_text: format_tokens(used, tokens),
            limit_text: format_tokens(limit, tokens),
        })
    }
}
