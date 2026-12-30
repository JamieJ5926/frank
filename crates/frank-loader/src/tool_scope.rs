use std::collections::BTreeMap;

/// The first root a seat's `write(glob)` scope names that `tools.writeScopeRoots` (`roots`) does not map.
/// A seat with such a root runs with no write tool.
pub fn unmapped_write_root(
    roots: &BTreeMap<String, String>,
    scopes: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    scopes
        .get("write")?
        .iter()
        .map(|glob| glob.split_once('/').map_or(glob.as_str(), |(root, _)| root))
        .find(|root| !roots.contains_key(*root))
        .map(str::to_owned)
}

/// The one line that names a seat's unmapped write root and the key to set.
pub fn unmapped_write_notice(seat: &str, root: &str) -> String {
    format!(
        "seat `{seat}`: its write scope names root `{root}`, which tools.writeScopeRoots does not map, so the seat runs with no write tool; set tools.writeScopeRoots.{root} to an absolute directory in settings.toml"
    )
}

/// Splits one `tools` entry into its tool name and, when it has parentheses, its globs. Returns the
/// reason the entry is malformed.
pub(crate) fn split_tool_entry(entry: &str) -> Result<(String, Option<Vec<String>>), &'static str> {
    let Some(open) = entry.find('(') else {
        if entry.contains(')') {
            return Err("it has a ) with no (");
        }
        return Ok((entry.to_owned(), None));
    };
    let inner = entry[open + 1..]
        .strip_suffix(')')
        .ok_or("it has no closing )")?;
    let name = entry[..open].trim();
    if name.is_empty() {
        return Err("no tool name comes before the (");
    }
    if inner.contains(['(', ')']) {
        return Err("it has a nested parenthesis");
    }
    let globs: Vec<String> = inner.split(',').map(|glob| glob.trim().to_owned()).collect();
    if globs.iter().any(String::is_empty) {
        return Err("a glob is empty");
    }
    Ok((name.to_owned(), Some(globs)))
}

