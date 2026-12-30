use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_state::hub_view;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Msg,
    timing: Timing::Immediate,
    name: "msg",
    description: "Send a message to an agent",
    argument_hint: Some("<agent> <text>"),
    arguments: no_arguments,
}];

/// `/msg <agent> <text>`: sends `text` to `agent` as the root. A missing hub or agent is one
/// transcript line naming the problem, never an error exit. A usage error leaves the line in the
/// input, so the return is false.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let Some((target, text)) = split_target(rest) else {
        let usage = ui.state.texts().hub_msg_usage.clone();
        ui.state.push_notice(usage);
        return false;
    };
    deliver(ui, chat, target, text).await;
    true
}

/// Sends one chat message through the daemon's hub as the root, and prints one line per receipt.
pub(in crate) async fn deliver(ui: &mut Ui<'_>, chat: &Chat, target: &str, text: &str) {
    match chat.send_mail(target, text).await {
        Ok(receipts) => {
            for receipt in receipts {
                let texts = ui.state.texts();
                let line = if receipt.delivered {
                    hub_view::sent_line(&receipt.to, texts)
                } else {
                    hub_view::undelivered_line(&receipt.to, receipt.reason.as_deref(), texts)
                };
                ui.state.push_notice(line);
            }
        }
        Err(error) => ui.state.push_notice(format!("{error:#}")),
    }
}

/// The target and the text of `rest`, split at the first whitespace. `None` when either half is
/// missing.
fn split_target(rest: &str) -> Option<(&str, &str)> {
    let (target, text) = rest.trim_start().split_once(char::is_whitespace)?;
    let text = text.trim();
    (!target.is_empty() && !text.is_empty()).then_some((target, text))
}
