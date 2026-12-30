//! The value checks `frank config models` runs before it writes: the price flags, a thinking map,
//! a credential argv, and each `--set KEY=VALUE` edit against the row it would leave. The verbs
//! themselves live in `models.rs`.

use frank_ai::catalog::ModelRow;
use frank_types::ThinkingLevel;

use super::models::Refusal;

/// The price flags that are set, as `(field, value)`. A price is finite and not negative; the
/// check runs before any write, for `add` and `price` alike.
pub(super) fn priced(prices: &[(&str, Option<f64>)]) -> Result<Vec<(String, toml::Value)>, Refusal> {
    prices
        .iter()
        .filter_map(|(field, price)| price.map(|price| (*field, price)))
        .map(|(field, price)| {
            if price.is_finite() && price >= 0.0 {
                Ok((field.to_owned(), toml::Value::Float(price)))
            } else {
                Err(Refusal::Input(format!(
                    "`{field}` price must be a finite number of zero or more, not {price}"
                )))
            }
        })
        .collect()
}

/// `level=value` pairs from `--thinking-map`. A level outside the ladder is refused.
pub(super) fn parse_thinking_map(text: &str) -> Result<Vec<(String, String)>, Refusal> {
    let pairs = text
        .split(',')
        .map(|pair| {
            let (level, value) = pair.split_once('=').ok_or_else(|| {
                Refusal::Input(format!("thinking map entry `{pair}` needs level=value"))
            })?;
            Ok((level.trim().to_owned(), value.trim().to_owned()))
        })
        .collect::<Result<Vec<_>, Refusal>>()?;
    check_levels(pairs.iter().map(|(level, _)| level.as_str()))?;
    Ok(pairs)
}

fn check_levels<'a>(levels: impl Iterator<Item = &'a str>) -> Result<(), Refusal> {
    for level in levels {
        if ThinkingLevel::from_name(level).is_none() {
            return Err(Refusal::Input(format!("unknown thinking level `{level}`")));
        }
    }
    Ok(())
}

/// The argv of `--credential-command`: comma-separated, no argument empty.
pub(super) fn split_argv(text: &str) -> Result<Vec<String>, Refusal> {
    let argv: Vec<String> = text.split(',').map(|arg| arg.trim().to_owned()).collect();
    if argv.iter().any(String::is_empty) {
        return Err(Refusal::Input(format!(
            "credential command `{text}` has an empty argument"
        )));
    }
    Ok(argv)
}

pub(super) fn string_array(items: &[String]) -> toml::Value {
    toml::Value::Array(
        items
            .iter()
            .map(|item| toml::Value::String(item.clone()))
            .collect(),
    )
}

/// `KEY=VALUE` from `--set`; the value is one TOML value.
pub(super) fn parse_set(pair: &str) -> Result<(String, toml::Value), Refusal> {
    let (key, text) = pair
        .split_once('=')
        .ok_or_else(|| Refusal::Input(format!("`{pair}` needs KEY=VALUE")))?;
    let key = key.trim();
    if key == "provider" || key == "id" {
        return Err(Refusal::Input(format!(
            "`{key}` names the row; use frank config models rm and add to change it"
        )));
    }
    let mut wrapper: toml::Table = format!("v = {text}")
        .parse()
        .map_err(|error| Refusal::Input(format!("`{text}` is not a TOML value: {error}")))?;
    let value = wrapper
        .remove("v")
        .ok_or_else(|| Refusal::Input(format!("`{text}` is not a TOML value")))?;
    Ok((key.to_owned(), value))
}

/// One price must be a finite number of zero or more, the rule `priced` applies to the flags.
fn check_price(field: &str, value: &toml::Value) -> Result<(), Refusal> {
    let price = match value {
        toml::Value::Float(price) => *price,
        toml::Value::Integer(price) => *price as f64,
        _ => {
            return Err(Refusal::Input(format!(
                "`cost.{field}` must be a number, not {value}"
            )));
        }
    };
    if price.is_finite() && price >= 0.0 {
        Ok(())
    } else {
        Err(Refusal::Input(format!(
            "`{field}` price must be a finite number of zero or more, not {price}"
        )))
    }
}

/// The checks an edit's fields must pass against the row they would leave: a thinking map names
/// only ladder levels, a credential command is a non-empty argv, and a reasoning row keeps `max`.
pub(super) fn check_fields(fields: &[(String, toml::Value)], row: &ModelRow) -> Result<(), Refusal> {
    let mut levels: Vec<String> = row
        .model
        .thinking_level_map
        .as_ref()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    let mut reasoning = row.model.reasoning;
    let mut touches_rule = false;
    for (key, value) in fields {
        // A price set with `--set cost.<field>=N` or `--set cost={...}` gets the same check as `add`.
        if key == "cost" {
            let table = value.as_table().ok_or_else(|| {
                Refusal::Input("`cost` must be a TOML table of prices".to_owned())
            })?;
            for (field, price) in table {
                check_price(field, price)?;
            }
        } else if let Some(field) = key.strip_prefix("cost.") {
            check_price(field, value)?;
        }
        // A dotted `thinkingLevelMap.<level>` names one level of the map the row keeps.
        if let Some(level) = key.strip_prefix("thinkingLevelMap.") {
            check_levels(std::iter::once(level))?;
            if !levels.iter().any(|known| known == level) {
                levels.push(level.to_owned());
            }
            touches_rule = true;
            continue;
        }
        match (key.as_str(), value) {
            ("thinkingLevelMap", toml::Value::Table(table)) => {
                check_levels(table.keys().map(String::as_str))?;
                levels = table.keys().cloned().collect();
                touches_rule = true;
            }
            ("thinkingLevelMap", _) => {
                return Err(Refusal::Input(
                    "thinkingLevelMap is a TOML table of level = value".to_owned(),
                ));
            }
            ("reasoning", toml::Value::Boolean(on)) => {
                reasoning = *on;
                touches_rule = true;
            }
            ("credentialCommand", toml::Value::Array(items))
                if !items.is_empty() && items.iter().all(toml::Value::is_str) => {}
            ("credentialCommand", _) => {
                return Err(Refusal::Input(
                    "credentialCommand is a non-empty array of strings".to_owned(),
                ));
            }
            _ => {}
        }
    }
    // A shipped reasoning row may lack a map; only an edit that sets `reasoning` or the map is held to the rule.
    if touches_rule && reasoning && !levels.iter().any(|level| level == "max") {
        return Err(Refusal::Input(
            "a reasoning row needs a thinkingLevelMap with `max`".to_owned(),
        ));
    }
    Ok(())
}
