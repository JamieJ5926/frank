use super::catchup::under_deadline;
use super::entries::{Command, CommandDef, Timing, no_arguments};
use super::msg::deliver;
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_rpc::client::UnixClient;
use frank_rpc::commands::inbox::InboxCall;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Reply,
    timing: Timing::Immediate,
    name: "reply",
    description: "Reply to the agent that last messaged the root, or answer an inbox item",
    argument_hint: Some("[<item-id>] <text>"),
    arguments: no_arguments,
}];

/// `/reply <text>`: answers the agent that last messaged the root. `/reply <item-id> <answer>`
/// answers that inbox item instead when its id is one the daemon lists. A usage error leaves the
/// line in the input, so the return is false.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let text = rest.trim();
    if text.is_empty() {
        let usage = ui.state.texts().hub_reply_usage.clone();
        ui.state.push_notice(usage);
        return false;
    }
    if let Some((id, answer)) = text.split_once(char::is_whitespace) {
        if let Some(taken) = answer_item(ui, id, answer.trim()).await {
            return taken;
        }
    }
    let Some(from) = ui.state.last_from().map(str::to_owned) else {
        let nobody = ui.state.texts().hub_reply_nobody.clone();
        ui.state.push_notice(nobody);
        return false;
    };
    deliver(ui, chat, &from, text).await;
    true
}

/// Answers inbox item `id` with `answer` when `id` is an item the daemon lists. `None` when it is
/// not one, or the daemon cannot be asked, so the line goes to the hub as a message instead.
/// `Some(false)` when the item is listed but the answer is refused: the line stays in the input.
async fn answer_item(ui: &mut Ui<'_>, id: &str, answer: &str) -> Option<bool> {
    let socket = ui.daemon.socket();
    let listed = under_deadline(async {
        let mut client = UnixClient::connect(&socket).await?;
        Ok::<_, anyhow::Error>(client.inbox(InboxCall::List { all: true }).await?)
    })
    .await
    .ok()?;
    if !listed.iter().any(|item| item.id == id) {
        return None;
    }
    if answer.is_empty() {
        let usage = ui.state.texts().hub_reply_usage.clone();
        ui.state.push_notice(usage);
        return Some(false);
    }
    let posted = under_deadline(async {
        let mut client = UnixClient::connect(&socket).await?;
        Ok::<_, anyhow::Error>(
            client
                .inbox(InboxCall::Answer {
                    item: id.to_owned(),
                    answer: answer.to_owned(),
                    selected: Vec::new(),
                    by: Some("chat".to_owned()),
                })
                .await?,
        )
    })
    .await;
    match posted {
        Ok(_) => {
            ui.state.push_notice(format!("[{id}] answered: {answer}"));
            Some(true)
        }
        Err(error) => {
            ui.state.push_notice(format!("{error:#}"));
            Some(false)
        }
    }
}
