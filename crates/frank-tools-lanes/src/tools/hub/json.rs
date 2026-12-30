//! The argument readers and the JSON shapes the hub tool hands back. Split out of `hub.rs` to keep
//! that file under the bloat budget; nothing here touches the hub itself.

use anyhow::{Result, anyhow};
use frank_types::JsonObject;
use serde_json::{Map, Value, json};

use crate::msg::Receipt;

pub(super) fn str_arg<'a>(args: &'a JsonObject, key: &str) -> Option<&'a str> {
    // A blank argument reads as absent: a model that fills every schema field leaves the unused
    // ones empty strings, and an empty target, room or filter is no target, room or filter.
    map_str(args, key)
}

/// The one place a blank string reads as absent, for top-level args and `group` fields alike.
pub(super) fn map_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

pub(super) fn u64_arg(args: &JsonObject, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

pub(super) fn bool_arg(args: &JsonObject, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

/// The `group` fan-out target, present only when it names a real channel: a group whose fields
/// are all empty, or a null or non-object `group`, reads as absent so the send falls through to
/// `to`.
pub(super) fn group_arg(args: &JsonObject) -> Option<&Map<String, Value>> {
    args.get("group")
        .and_then(Value::as_object)
        .filter(|group| map_str(group, "channel").is_some())
}

pub(super) fn channel_arg<'a>(args: &'a JsonObject, op: &str) -> Result<&'a str> {
    str_arg(args, "channel").ok_or_else(|| anyhow!("{op} requires `channel` string"))
}

pub(super) fn receipts_json(receipts: &[Receipt], fanout: bool) -> Value {
    let failed: Vec<&str> = receipts
        .iter()
        .filter(|r| !r.delivered)
        .map(|r| r.to.as_str())
        .collect();
    let mut out = if fanout {
        json!({
            "sent": receipts.len(),
            "queued": receipts.iter().filter(|r| r.delivered).count(),
            "failed": failed,
        })
    } else {
        let sent: Vec<&str> = receipts.iter().map(|r| r.to.as_str()).collect();
        let queued: Vec<&str> = receipts
            .iter()
            .filter(|r| r.delivered)
            .map(|r| r.to.as_str())
            .collect();
        json!({"sent": sent, "queued": queued, "failed": failed})
    };
    let mut reasons = Map::new();
    for receipt in receipts {
        if let Some(reason) = &receipt.reason {
            reasons.insert(receipt.to.clone(), json!(reason));
        }
    }
    if !reasons.is_empty() {
        out["reasons"] = Value::Object(reasons);
    }
    out
}
