//! Which stored MCP tools a seat offers: its `mcp` allow list and its `mcpExclude` deny list.

fn mcp_tool_prefix(server: &str) -> String {
    let sanitized: String = server
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("mcp__{sanitized}__")
}

/// Drops stored MCP tools a seat's `mcp` allow list omits or its `mcpExclude` names.
pub(super) fn drop_excluded_mcp(
    tools: Vec<frank_types::Tool>,
    exclude: &[String],
    allow: Option<&[String]>,
) -> Vec<frank_types::Tool> {
    if exclude.is_empty() && allow.is_none() {
        return tools;
    }
    let denied: Vec<String> = exclude
        .iter()
        .map(|server| mcp_tool_prefix(server))
        .collect();
    let allowed: Option<Vec<String>> =
        allow.map(|names| names.iter().map(|server| mcp_tool_prefix(server)).collect());
    tools
        .into_iter()
        .filter(|tool| {
            if !tool.name.starts_with("mcp__") {
                return true;
            }
            if denied.iter().any(|prefix| tool.name.starts_with(prefix)) {
                return false;
            }
            allowed
                .as_ref()
                .is_none_or(|prefixes| prefixes.iter().any(|prefix| tool.name.starts_with(prefix)))
        })
        .collect()
}
