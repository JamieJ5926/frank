//! The grant rule a seat's tools are offered by: a grant reaches a tool by naming it, or with `*`.

use std::collections::BTreeMap;

/// The grant and `frank.tools` value that match every tool.
const WILDCARD: &str = "*";

/// Whether a grant reaches one of a row's tools, by the rule `agent_tools` applies: a grant reaches a
/// name by naming it, or with `*`. `tools` maps a tool's agent-visible name to its own. Shared by the
/// bundled kernels and the frank rows a seat session starts (`LoadedMcpConfig::keep_reached`).
pub fn tools_reached(tools: &BTreeMap<String, String>, grants: &[String]) -> bool {
    tools.values().any(|name| {
        grants
            .iter()
            .any(|grant| grant == WILDCARD || grant == name)
    })
}
