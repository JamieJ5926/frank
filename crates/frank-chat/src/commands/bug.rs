use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Bug,
    timing: Timing::Immediate,
    name: "bug",
    description: "Print a bug report for this session (session, model, hint); it does not upload",
    argument_hint: Some("[hint]"),
    arguments: no_arguments,
}];

/// `/bug [hint]`: a local report the user can file. Pi uploads a bundle; Frank has no upload
/// endpoint, so this prints the session, the model and the hint to paste into a new issue.
pub(in crate) fn text(
    session: Option<&str>,
    provider: &str,
    model: &str,
    rest: &str,
) -> String {
    let hint = rest.trim();
    let session = session.unwrap_or("(none)");
    format!(
        "bug report\nsession: {session}\nmodel: {provider}/{model}\nhint: {hint}\ncopy this report into a new issue"
    )
}

/// `/bug`: shows the report. It sends nothing and uploads nothing.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let session = chat.session_id();
    ui.state.push_notice(text(
        session.as_deref(),
        &chat.provider(),
        &chat.model_id(),
        rest,
    ));
    true
}
