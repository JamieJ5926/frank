//! The `task` item schemas kept out of `parameters()`: inside that one `json!` literal they
//! exceed the macro's recursion limit.

use serde_json::{Value, json};

/// The `budget` item property. Kept out of `parameters()`: inside that one `json!` literal it
/// exceeds the macro's recursion limit.
pub(super) fn budget_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "requests": {"type": "integer", "minimum": 0},
            "inputTokens": {"type": "integer", "minimum": 0},
            "outputTokens": {"type": "integer", "minimum": 0},
            "usdMicros": {"type": "integer", "minimum": 0},
            "wallSecs": {"type": "integer", "minimum": 0},
            "accountUsage": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Refused at or over this account usage %."}
        },
        "additionalProperties": false
    })
}

/// The `models` item property: per-seat model grants for this tree, a root chat only.
pub(super) fn models_schema() -> Value {
    json!({
        "type": "object",
        "description": "Seat (or `stepDown:<seat>`) to model id. Root only.",
        "additionalProperties": {"type": "string"}
    })
}
