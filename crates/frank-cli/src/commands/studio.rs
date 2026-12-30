//! `frank studio`: the component studio, run over `frank_chat_state::studio`.
use std::process::ExitCode;

use frank_chat_state::studio::{self, StudioArgs};

use super::{exit_code, guarded_write};

pub(crate) fn run(
    theme: &Option<String>,
    pick: &Option<String>,
    colour: Option<u8>,
    preset: &Option<String>,
    part: &Option<String>,
    r#loop: Option<bool>,
    trust_override: Option<bool>,
) -> ExitCode {
    // A lane tool process must not write the live agent dir, so the write runs behind the
    // lane guard, as every CLI settings writer does.
    guarded_write(|| {
        exit_code(studio::run(
            StudioArgs {
                theme: theme.as_deref(),
                pick: pick.as_deref(),
                colour,
                preset: preset.as_deref(),
                part: part.as_deref(),
                r#loop,
            },
            trust_override,
        ))
    })
}
