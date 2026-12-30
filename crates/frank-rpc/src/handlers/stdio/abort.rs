use serde_json::Value;

/// An idle abort has nothing to stop, so it answers with no data.
pub(crate) fn idle() -> Option<Value> {
    None
}
