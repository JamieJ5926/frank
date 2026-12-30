use std::collections::BTreeMap;

use frank_ai::cache::CacheRetention;
use frank_types::QueueMode;

use crate::{DefaultProjectTrust, QueueModeSetting, SkillInvocationSetting};
use super::*;

/// The edit that sets registry key `id` to `text`, parsed as the key's type. Nothing is written: a
/// caller that must check or back up the file first takes this edit and saves it itself.
pub fn value_edit(id: &str, text: &str) -> Result<Edit> {
    let meta = lookup(id).with_context(|| format!("unknown settings key `{id}`"))?;
    let mut edit = Edit::new();
    match meta.ty {
        SettingTy::Bool => edit.set(
            meta.id,
            text.parse::<bool>()
                .with_context(|| format!("{id}: expected bool (true or false), got {text:?}"))?,
        ),
        SettingTy::Int => edit.set(
            meta.id,
            text.parse::<i64>()
                .with_context(|| format!("{id}: expected integer, got {text:?}"))?,
        ),
        SettingTy::Float => edit.set(
            meta.id,
            text.parse::<f64>()
                .with_context(|| format!("{id}: expected number, got {text:?}"))?,
        ),
        SettingTy::Enum(values) if !values.contains(&text) => {
            bail!("{id}: expected one of {values:?}, got {text:?}");
        }
        SettingTy::List(_) | SettingTy::Table(_) => {
            // A list or table value arrives as TOML text (`["a"]`, `{a = 1}`); anything else
            // names the expected type instead of silently storing a string. A string list also
            // takes bare comma tokens (`[read,find]`) when its registry element type is text.
            let value: toml::Value = match format!("v = {text}").parse::<toml::Table>() {
                Ok(mut table) => {
                    let value = table
                        .remove("v")
                        .with_context(|| format!("{id}: expected {}, got {text:?}", meta.ty.name()))?;
                    if let Some(key) = table.keys().next() {
                        bail!("{id}: expected {}, got {text:?}: unexpected key `{key}`", meta.ty.name());
                    }
                    value
                }
                Err(error) => match meta.ty {
                    SettingTy::List(element) if is_string_element(element) && text.starts_with('[') => {
                        bare_string_list(id, text)?
                    }
                    _ => {
                        return Err(error)
                            .with_context(|| format!("{id}: expected {}, got {text:?}", meta.ty.name()));
                    }
                },
            };
            let fits = match meta.ty {
                SettingTy::List(_) => value.is_array(),
                _ => value.is_table(),
            };
            if !fits {
                bail!("{id}: expected {}, got {text:?}", meta.ty.name());
            }
            edit.set(meta.id, value);
        }
        _ => edit.set(meta.id, text),
    }
    Ok(edit)
}

/// Whether a registry list's element type names text, so its entries may be written as bare tokens.
fn is_string_element(element: &str) -> bool {
    matches!(element, "str" | "path" | "role" | "model" | "tool name" | "seat name")
}

/// The bare comma form of a string list, `[read,find]`: each entry is trimmed, an empty entry is refused, and so is
/// an entry holding a quote character, since a quoted list must quote every entry (TOML parses it before this runs).
fn bare_string_list(id: &str, text: &str) -> Result<toml::Value> {
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .with_context(|| format!("{id}: expected list, got {text:?}"))?;
    let mut entries = Vec::new();
    for entry in inner.split(',').map(str::trim) {
        if entry.is_empty() {
            bail!("{id}: empty list entry in {text:?}");
        }
        if entry.contains('"') || entry.contains('\'') {
            bail!("{id}: quoted entry {entry:?} in {text:?} mixes quotes with bare entries; quote every entry or none");
        }
        entries.push(toml::Value::String(entry.to_owned()));
    }
    Ok(toml::Value::Array(entries))
}

pub(crate) fn text_or_unset(value: &Option<String>) -> String {
    value.clone().unwrap_or_else(|| "unset".to_owned())
}

/// A table key as JSON, `{"a":"b"}`, with keys in sorted order.
pub(crate) fn json_map(map: &BTreeMap<String, String>) -> String {
    serde_json::to_string(map).unwrap_or_else(|_| "{}".to_owned())
}

pub(crate) fn trust_name(trust: DefaultProjectTrust) -> &'static str {
    match trust {
        DefaultProjectTrust::Ask => "ask",
        DefaultProjectTrust::Always => "always",
        DefaultProjectTrust::Never => "never",
    }
}

pub(crate) fn queue_mode_name(mode: QueueModeSetting) -> &'static str {
    QueueMode::from(mode).as_str()
}

pub(crate) fn skill_invocation_name(mode: SkillInvocationSetting) -> &'static str {
    match mode {
        SkillInvocationSetting::Reference => "reference",
        SkillInvocationSetting::Inline => "inline",
    }
}

pub(crate) fn retention_name(retention: CacheRetention) -> &'static str {
    match retention {
        CacheRetention::Short => "short",
        CacheRetention::Long => "long",
        CacheRetention::None => "none",
    }
}
