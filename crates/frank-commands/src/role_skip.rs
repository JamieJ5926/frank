//! The folded skip reason of a seat: why the runtime loader leaves it out. `role_show` re-exports it
//! so its callers keep the `role_show` path.

use anyhow::Result;
use frank_runtime::generation;
use frank_runtime::runtime::setup::Setup;

/// The reason the runtime loader skips seat `name` once `extends` folds onto its base, `None` when it
/// loads. It reads the same folded view `max_tool_calls` does; `json` reads the unfolded folder.
pub fn folded_skip_reason(name: &str, trust_override: Option<bool>) -> Result<Option<String>> {
    let setup = Setup::load(trust_override)?;
    let seats = frank_loader::Seats::load_with(
        &setup.role_roots(),
        &generation::plugin_agent_dirs(&setup)?,
    );
    Ok(seats.skip_reason(name).map(str::to_owned))
}
