use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.tools.expandBodies",
    "Expand or collapse tool and error bodies",
    &["alt+z"],
);
