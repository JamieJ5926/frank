use frank_archive::session_archive::tracked_asks::Tracked;
use serde_json::{Value, json};

/// The text form of the asks: a summary line counting the open, launched, failed, cancelled and
/// landed asks and the asks with no root source message, then the 10 newest asks that are still open
/// work (OPEN, LAUNCHED, FAILED or CANCELLED), one row each. A row's words are collapsed onto one line and cut at 90 characters.
pub(crate) fn print_asks(tracked: &Tracked) {
    let count = |label: &str| tracked.asks.iter().filter(|a| a.state.label() == label).count();
    println!(
        "open asks: {} open, {} launched, {} failed, {} cancelled, {} landed, {} with no root source message",
        count("OPEN"),
        count("LAUNCHED"),
        count("FAILED"),
        count("CANCELLED"),
        count("LANDED"),
        tracked.no_source,
    );
    let listed = tracked
        .asks
        .iter()
        .filter(|a| matches!(a.state.label(), "OPEN" | "LAUNCHED" | "FAILED" | "CANCELLED"))
        .take(10);
    for ask in listed {
        let words: String = ask
            .words
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(90)
            .collect();
        println!("R{} {} x{} {}", ask.ask, ask.state.shown(), ask.mentions, words);
    }
}

/// The text form of an ask section whose archive could not be read: the summary line names the
/// reason and prints no counts.
pub(crate) fn print_unavailable(error: &str) {
    println!("open asks: unavailable ({error})");
}

/// The `openAsks` json: every tracked ask, every state, newest first. Empty when there are none.
pub(crate) fn asks_json(tracked: &Tracked) -> Value {
    Value::Array(
        tracked
            .asks
            .iter()
            .map(|ask| {
                json!({
                    "ask": ask.ask,
                    "state": ask.state.shown(),
                    "unit": ask.state.unit(),
                    "evidence": ask.state.evidence(),
                    "mentions": ask.mentions,
                    "words": ask.words,
                })
            })
            .collect(),
    )
}
