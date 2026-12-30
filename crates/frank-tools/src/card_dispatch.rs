//! The card hooks a built-in tool's registry entry carries: the header argument, the card body and
//! the settled header. Each dispatcher looks the tool up in `crate::ENTRIES` and falls through to
//! `None` for a name no entry carries.

use frank_tool_api::api::CardBody;
use frank_tool_api::card;

use crate::env::Entry;

fn find_entry(name: &str) -> Option<&'static Entry> {
    crate::ENTRIES
        .iter()
        .copied()
        .find(|entry| entry.name.as_str() == name)
}

/// The header argument a tool card shows in place of the compact JSON; `None` keeps that default.
pub fn card_args(name: &str, args: &frank_types::JsonObject) -> Option<String> {
    find_entry(name)?
        .card
        .args
        .and_then(|hook| hook(args))
        .or_else(|| card::summary(name, args))
}

/// The card body a successful tool result shows in place of its output text; `None` keeps that.
pub fn card_body(name: &str, details: Option<&serde_json::Value>) -> Option<CardBody> {
    find_entry(name)?
        .card
        .body
        .and_then(|hook| hook(details))
}

/// Whether a tool's entry carries a card body hook, so its calls show a card while they run.
pub fn has_card_body(name: &str) -> bool {
    find_entry(name).is_some_and(|entry| entry.card.body.is_some())
}

/// The header a tool card shows once its result settles, in place of the args it started with;
/// `None` keeps them.
pub fn card_header(name: &str, details: Option<&serde_json::Value>) -> Option<String> {
    find_entry(name)?
        .card
        .header
        .and_then(|hook| hook(details))
}
