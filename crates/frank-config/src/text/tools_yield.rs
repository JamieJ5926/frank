use serde::Deserialize;

/// The `[tools.yield]` section: the shipped text of the `yield` tool and its `BLOCKED` refusal.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct YieldText {
    /// The choices only the user may make: these are what may still stop a unit `BLOCKED`.
    pub user_only_choices: String,
    /// The `take_named_default` rule: a reversible choice is taken by the unit, not blocked on.
    pub take_named_default: String,
    /// The tool description shown to the model, with `{userOnlyChoices}` filled in.
    pub description: String,
    /// The refusal when a `BLOCKED` yield asked nobody, with `{takeNamedDefault}` and
    /// `{userOnlyChoices}` filled in.
    pub no_message: String,
}
