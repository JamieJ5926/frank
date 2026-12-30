use frank_rpc::port::ModelChoice;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::ScopedModels,
    timing: Timing::Immediate,
    name: "scoped-models",
    description: "List the models this session's enabledModels scope offers, current marked *",
    argument_hint: Some("[filter]"),
    arguments: no_arguments,
}];

/// `/scoped-models [filter]`: the rows `enabledModels` leaves in the model cycle (`available_models`).
/// An empty scope is every catalog row. A filter keeps a row whose `provider/id` or display name
/// contains it, ignoring ASCII case. The current model is marked `*`.
pub(in crate) fn text(
    models: &[ModelChoice],
    provider: &str,
    id: &str,
    rest: &str,
) -> String {
    let needle = rest.trim().to_ascii_lowercase();
    let lines: Vec<String> = models
        .iter()
        .filter(|model| {
            if needle.is_empty() {
                return true;
            }
            let qualified = format!("{}/{}", model.provider, model.id);
            qualified.to_ascii_lowercase().contains(&needle)
                || model.name.to_ascii_lowercase().contains(&needle)
        })
        .map(|model| {
            let mark = if model.provider == provider && model.id == id {
                "*"
            } else {
                " "
            };
            format!("{mark} {}/{}  {}", model.provider, model.id, model.name)
        })
        .collect();
    if lines.is_empty() {
        if needle.is_empty() {
            "no scoped models".to_owned()
        } else {
            format!("no scoped models match {needle}")
        }
    } else {
        lines.join("\n")
    }
}

/// `/scoped-models`: prints the scoped list. It does not open the picker `/model` owns.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    match chat.available_models() {
        Ok(models) => ui
            .state
            .push_notice(text(&models, &chat.provider(), &chat.model_id(), rest)),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
