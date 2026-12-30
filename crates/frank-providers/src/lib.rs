//! The protocols a Frank process serves. `frank` and `frank-daemon` call `install` first in `main`,
//! because the registry takes its entries once per process and a request reads the table. The
//! `scripted` feature adds the dev-only scripted provider and is on by default in `frank-providers`,
//! so the `frank-daemon` built in the same cargo invocation has it too.

use anyhow::Result;
use frank_ai::registry;

/// The anthropic-messages protocol, and the scripted one in a scripted build.
#[cfg(feature = "scripted")]
pub fn install() -> Result<()> {
    registry::install(&[
        &frank_ai_anthropic::anthropic_messages::ENTRY,
        &frank_ai_scripted::ENTRY,
    ])
}

/// The anthropic-messages protocol.
#[cfg(not(feature = "scripted"))]
pub fn install() -> Result<()> {
    registry::install(&[&frank_ai_anthropic::anthropic_messages::ENTRY])
}
