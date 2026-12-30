use frank_session::session::{PartKind, PromptReceipt, ReceiptVerdict, compare};

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Receipt,
    timing: Timing::Immediate,
    name: "receipt",
    description: "Show the prompt receipt of the last run: one line per block, the body hash and the verdict",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/receipt`: the prompt receipt of the last run.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    match chat.receipt() {
        Some(receipt) => ui.state.push_notice(report(&receipt)),
        None => ui
            .state
            .push_error("/receipt: no run has built a receipt yet".to_owned()),
    }
    true
}

/// The `/receipt` report: one `<kind> <source> <sha256 first 12> <bytes>` line per prompt block,
/// then the posted body's hash and the verdict `compare` reaches with no proxy body to match it
/// against.
fn report(receipt: &PromptReceipt) -> String {
    let mut lines: Vec<String> = receipt
        .parts
        .iter()
        .map(|part| {
            format!(
                "{} {} {} {}",
                part_kind_word(part.kind),
                part.source_id,
                part.sha256.chars().take(12).collect::<String>(),
                part.bytes,
            )
        })
        .collect();
    lines.push(format!(
        "body {}",
        receipt
            .posted_body_sha256
            .chars()
            .take(12)
            .collect::<String>()
    ));
    lines.push(format!(
        "{}: {}",
        receipt.run_id,
        verdict_text(compare(receipt, None))
    ));
    lines.join("\n")
}

fn part_kind_word(kind: PartKind) -> &'static str {
    match kind {
        PartKind::Role => "role",
        PartKind::Brief => "brief",
        PartKind::Skill => "skill",
        PartKind::Context => "context",
        PartKind::Tools => "tools",
        PartKind::Other => "other",
    }
}

fn verdict_text(verdict: ReceiptVerdict) -> String {
    match verdict {
        ReceiptVerdict::Match => "match".to_owned(),
        ReceiptVerdict::Diverge { posted, proxy } => format!("diverged from {posted} to {proxy}"),
        ReceiptVerdict::TraceAbsent => "trace absent".to_owned(),
        ReceiptVerdict::ProxyBodyAbsent => "no proxy body".to_owned(),
    }
}
