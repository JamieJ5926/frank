//! The prefixes a tool path carries to reach a device.

/// The prefix a `read` or `write` path carries to reach a device, as `fr://memory`.
pub const URL_PREFIX: &str = "fr://";

/// The old spelling of `URL_PREFIX`. It is still accepted because running lanes, the user's live prompt
/// and stored sessions use it; each use is counted. Delete it (and its test) when seven days show
/// zero uses.
pub const LEGACY_PREFIX: &str = "xd://";
