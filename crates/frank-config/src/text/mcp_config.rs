use serde::Deserialize;

/// The `[mcp.config]` section: every message the MCP config loader, its `[mcp]` key checks and
/// the credential resolver print.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfigText {
    pub expected_object: String,
    pub missing_base: String,
    pub override_keys: String,
    pub conflicting_name: String,
    pub invalid_name: String,
    pub not_object: String,
    pub description_type: String,
    pub timeout_type: String,
    pub timeout_secs_type: String,
    pub timeout_both: String,
    pub legacy_sse: String,
    pub url_scheme: String,
    pub headers_type: String,
    pub args_type: String,
    pub env_type: String,
    pub cwd_type: String,
    pub needs_transport: String,
    pub enabled_type: String,
    pub exposure_field: String,
    pub tool_exposure_field: String,
    pub exposure_unsupported: String,
    pub exposure_value: String,
    pub tool_exposure_map: String,
    pub resolve_command: String,
    pub resolve_env_missing: String,
    pub resolve_env_missing_many: String,
    pub env_description: String,
    pub command_timeout_range: String,
    pub command_poll_range: String,
}
