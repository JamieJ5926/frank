use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use crate::child_nav::ChildOp;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Child,
    timing: Timing::Immediate,
    name: "child",
    description: "List child sessions, or open the next, previous, or parent",
    argument_hint: Some("list|next|prev|back|open <id>"),
    arguments: no_arguments,
}];

/// `/child [list|next|prev|back|open <id>]`: the child list the chat can open read-only, and the
/// moves over it. A bare `/child` lists.
pub(in crate) fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let word = rest.trim();
    let op = match word {
        "" | "list" => ChildOp::List,
        "next" => ChildOp::Next,
        "prev" | "previous" => ChildOp::Prev,
        "back" => ChildOp::Back,
        other => match other.strip_prefix("open ") {
            Some(id) => ChildOp::Open(id.trim().to_owned()),
            None => ChildOp::Open(other.to_owned()),
        },
    };
    ui.child_op(chat, op)
}
