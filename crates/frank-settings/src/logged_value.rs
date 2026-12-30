//! What the settings change log records for a value. The log is append-only and a secret can sit in
//! any free text, so a value is written in full only when it cannot hold one: a boolean, a number, a
//! choice the key's spec names, model and provider ids, or a thinking level name on a
//! `thinkingLevelsByRole` row. Every other value records its kind and size. No value is ever hashed.

use frank_types::ThinkingLevel;

use crate::{SettingTy, lookup};

/// The keys that hold only model or provider ids and whose spec type does not say so (a
/// `List("model")` key needs no entry). A row under one of them is covered with it.
const ID_KEYS: &[&str] = &[
    "modelRoles",
    "modelSets",
    "task.panels",
    "task.stepDown",
    "defaultModel",
    "defaultProvider",
    "disabledProviders",
    "enabledProviders",
    "memory.model",
    "decision.model",
    "decision.principlesModel",
    "judge.model",
    "judge.checkModel",
    "compaction.summaryModel",
    "compaction.laneSummaryModel",
    "plan.costModel",
    "prewalk.model",
    "webSearch.model",
    "find.judgeModel",
    "proxy.upstream",
    "proxy.models",
    "doctor.probeModels",
    "lanes.refillDenyModels",
];

/// The longest run of letters and digits an id may hold. Model and provider ids are short words
/// joined by punctuation; a longer run is taken for a key or a token.
const MAX_ID_RUN: usize = 20;

/// The log text of `value`, the value of the setting at `keys`.
pub(crate) fn logged(keys: &[String], value: &toml::Value) -> String {
    let written_in_full = match value {
        toml::Value::Boolean(_) | toml::Value::Integer(_) | toml::Value::Float(_) => true,
        _ => {
            is_choice(keys, value)
                || is_role_level(keys, value)
                || (holds_ids(keys) && only_ids(value))
        }
    };
    if written_in_full {
        inline(value)
    } else {
        kind_and_size(value)
    }
}

/// Whether `value` is one of the fixed choices the spec of the key names.
fn is_choice(keys: &[String], value: &toml::Value) -> bool {
    let Some(SettingTy::Enum(choices)) = lookup(&keys.join(".")).map(|meta| meta.ty) else {
        return false;
    };
    value.as_str().is_some_and(|text| choices.contains(&text))
}

/// Whether `keys` is a role's `thinkingLevelsByRole` row and `value` one of the seven level names.
fn is_role_level(keys: &[String], value: &toml::Value) -> bool {
    matches!(keys, [table, _role] if table == "thinkingLevelsByRole")
        && value.as_str().and_then(ThinkingLevel::from_name).is_some()
}

/// Whether `keys` names a key that holds only ids, or a row under one.
fn holds_ids(keys: &[String]) -> bool {
    (1..=keys.len()).any(|len| {
        let id = keys[..len].join(".");
        ID_KEYS.contains(&id.as_str())
            || lookup(&id).is_some_and(|meta| meta.ty == SettingTy::List("model"))
    })
}

/// Whether every string in `value`, row names included, has the plain form of an id.
fn only_ids(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(text) => is_id(text),
        toml::Value::Array(items) => items.iter().all(only_ids),
        toml::Value::Table(table) => table
            .iter()
            .all(|(name, value)| is_id(name) && only_ids(value)),
        toml::Value::Datetime(_) => false,
        _ => true,
    }
}

/// Whether `text` is `id`, `provider/id` or `@role`, each with an optional `@level`, or empty. A URL,
/// text with spaces, a `NAME=value` pair and a long random run are not.
fn is_id(text: &str) -> bool {
    let text = text.strip_prefix('@').unwrap_or(text);
    let (id, level) = text.split_once('@').unwrap_or((text, ""));
    level.len() <= 8
        && level.bytes().all(|byte| byte.is_ascii_lowercase())
        && id.len() <= 128
        && !id.contains("//")
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/:".contains(&byte))
        && id
            .split(|c: char| !c.is_ascii_alphanumeric())
            .all(|run| run.len() <= MAX_ID_RUN)
}

/// `value` as TOML inline text on one line.
fn inline(value: &toml::Value) -> String {
    // A JSON string is a valid TOML basic string and escapes tabs and newlines.
    let quoted = |text: &str| serde_json::Value::from(text).to_string();
    match value {
        toml::Value::String(text) => quoted(text),
        toml::Value::Array(items) => {
            format!(
                "[{}]",
                items.iter().map(inline).collect::<Vec<_>>().join(", ")
            )
        }
        toml::Value::Table(table) => {
            let entries: Vec<String> = table
                .iter()
                .map(|(key, value)| format!("{} = {}", quoted(key), inline(value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        other => other.to_string(),
    }
}

/// `(text, 42 characters)`, `(list, 2 entries)` and the like: nothing of the value itself.
fn kind_and_size(value: &toml::Value) -> String {
    let (kind, size, one, many) = match value {
        toml::Value::String(text) => ("text", text.chars().count(), "character", "characters"),
        toml::Value::Array(items) => ("list", items.len(), "entry", "entries"),
        toml::Value::Table(table) => ("table", table.len(), "entry", "entries"),
        other => (
            other.type_str(),
            other.to_string().len(),
            "character",
            "characters",
        ),
    };
    let unit = if size == 1 { one } else { many };
    format!("({kind}, {size} {unit})")
}
