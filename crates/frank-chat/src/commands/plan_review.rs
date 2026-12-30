use anyhow::Result;

use super::copy::last_reply;
use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::PlanReview,
    timing: Timing::Immediate,
    name: "plan-review",
    description: "Review the plan: Enter executes it, Esc keeps planning",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/plan-review`: opens the review of the last reply while plan mode is on.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    if chat.plan_on() {
        let plan = last_reply(&chat.branch_messages());
        ui.state.open_plan_review(plan);
    } else {
        let notice = ui.app.text_table.tui.plan.review_not_active.clone();
        ui.state.push_notice(notice);
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
