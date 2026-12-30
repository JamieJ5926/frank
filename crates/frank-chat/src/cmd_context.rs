//! `/context`: what the next request carries, measured rather than inferred. The head line is old
//! Frank's `/context` line (earlier Frank `crates/frank_chat/src/slash_info/context.rs`), fed with
//! the used and window counts the footer's context segment already shows. The rows below it are the
//! blocks `frank prompt dump` counts, the tool definitions the request is sent, and the history the
//! session holds, so the byte total here is the number that command prints for this directory.

use frank_fmt::token_format::TokenFormat;

use super::remote::RemoteChat as Chat;
use super::state::ChatState;
use super::state::footer::context_percent;
use super::tree_rows::earlier_notice;
use frank_commands::config_show::{ContextLive, ContextReport};
use frank_commands::role_show::source_column;

/// Runs `/context` while the chat is idle, as `/dump` does: it rebuilds the setup the prompt is
/// assembled from.
pub async fn context(
    chat: &Chat,
    state: &mut ChatState,
    tokens: &TokenFormat<'_>,
    prefill_floor_ms: u64,
    decode_floor_ms: u64,
) {
    let live = ContextLive {
        model: chat.model_id(),
        window_tokens: chat.context_window(),
        used_tokens: state
            .footer(tokens, prefill_floor_ms, decode_floor_ms)
            .ctx
            .map(|counts| counts.used),
    };
    let history = chat.branch_messages();
    match frank_commands::config_show::context_report(chat.trust_override(), &history, live).await {
        Ok(report) => {
            let measured = report.prompt_tokens as u64 + report.tool_tokens as u64 + report.history_tokens;
            state.set_measured_context(Some(measured));
            state.push_notice(render(&report, measured));
            let earlier = chat.earlier_branch_messages();
            if earlier > 0 {
                state.push_notice(earlier_notice(earlier));
            }
        }
        Err(error) => state.push_error(format!("context: {error:#}")),
    }
}

/// The report as the transcript shows it. A used count the last reply has not reported yet falls
/// back to the measured size of the request, marked so it cannot be read as a provider figure.
pub fn render(report: &ContextReport, measured: u64) -> String {
    let (used, measured_mark) = match report.used_tokens {
        Some(used) => (used, ""),
        None => (measured, " (measured)"),
    };
    let mut out = match report.window_tokens.filter(|window| *window > 0) {
        Some(window) => {
            let percent = context_percent(used, window);
            format!(
                "context: {used} / {window} tokens ({percent:.1}%) model {}{measured_mark}",
                report.model
            )
        }
        None => format!(
            "context: {used} tokens, window unknown for model {}{measured_mark}",
            report.model
        ),
    };
    out.push_str(&format!(
        "\nprompt: {} bytes, {} tokens",
        report.prompt_bytes, report.prompt_tokens
    ));
    out.push_str(&format!(
        "\n{:<30} {:<50} {:>10} {:>10}",
        "part", "source", "bytes", "tokens"
    ));
    for block in &report.blocks {
        out.push_str(&format!(
            "\n{:<30} {:<50} {:>10} {:>10}",
            block.name,
            source_column(&block.source),
            block.bytes,
            block.tokens
        ));
    }
    out.push_str(&format!(
        "\ntools: {} definitions, {} bytes, {} tokens",
        report.tool_count, report.tool_bytes, report.tool_tokens
    ));
    out.push_str(&format!(
        "\nhistory: {} messages, {} tokens (estimated at {} chars per token)",
        report.history_messages, report.history_tokens, report.history_chars_per_token
    ));
    out
}
