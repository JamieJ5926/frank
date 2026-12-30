//! The fields a `find` call must name. A call names one of the five search fields, and a call that
//! names `grepKeywords` must name a query, pattern, fuzzy or path beside it.

use super::*;

/// Refuses a call with no search field, and a call whose only search field is `grepKeywords`.
pub(super) fn check(args: &JsonObject) -> Result<()> {
    // An empty string or array is a placeholder a caller left blank, so it names no field.
    let given = |name: &str| match args.get(name) {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    };
    if !["pattern", "query", "fuzzy", "grepKeywords", "path"].into_iter().any(given) {
        bail!("find needs one of: pattern, query, fuzzy, grepKeywords, path");
    }
    if given("grepKeywords") && !["pattern", "query", "fuzzy", "path"].into_iter().any(given) {
        bail!("find needs query with grepKeywords");
    }
    Ok(())
}
