//! Tool names on the wire. A row whose `wire_tool_names` lists the subscription client's names sends a request
//! tool under the matching name, and maps the name back on a reply.

/// The wire name of a request tool: the listed name that matches it ignoring ASCII case, else the
/// name unchanged.
pub(super) fn to_wire(wire_names: &[String], name: &str) -> String {
    wire_names
        .iter()
        .find(|wire| wire.eq_ignore_ascii_case(name))
        .cloned()
        .unwrap_or_else(|| name.to_owned())
}

/// The request tool name of a wire name: the request tool that matches it ignoring ASCII case, else
/// the name unchanged. With no `wire_names` the name is never mapped.
pub(super) fn from_wire(wire_names: &[String], tool_names: &[String], name: &str) -> String {
    if wire_names.is_empty() {
        return name.to_owned();
    }
    tool_names
        .iter()
        .find(|tool| tool.eq_ignore_ascii_case(name))
        .cloned()
        .unwrap_or_else(|| name.to_owned())
}
