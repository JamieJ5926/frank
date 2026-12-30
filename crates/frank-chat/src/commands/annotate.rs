use super::entries::{Command, CommandDef, Timing, no_arguments};
use super::review;
use frank_chat_state::annotate::AnnotateView;
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Annotate,
    timing: Timing::Immediate,
    name: "annotate",
    description: "Annotate the uncommitted diff, hunk by hunk.",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/annotate`: opens the overlay over the uncommitted diff.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            ui.state.push_error(format!("annotate: cwd: {error}"));
            return true;
        }
    };
    let diff = match review::git_diff(cwd).await {
        Ok(diff) => diff,
        Err(error) => {
            ui.state.push_error(format!("annotate: {error}"));
            return true;
        }
    };
    if diff.trim().is_empty() {
        ui.state.push_notice(
            "No uncommitted changes to annotate: `git status` shows the working tree.".to_owned(),
        );
        return true;
    }
    let view = AnnotateView::parse(&diff);
    if view.is_empty() {
        ui.state.push_notice(
            "No uncommitted changes to annotate: `git status` shows the working tree.".to_owned(),
        );
        return true;
    }
    view.open(&mut ui.state);
    true
}

