//! Checks the persisted text `merge_reply` produces when a dropped reply is
//! retried as a continuation.
//!
//! Each check joins a prefix reply and a retry reply the way the loop does on
//! a retry, then asserts the text a session file would hold.
#![allow(unused_extern_crates)]

use frank_agent::agent_loop::merge_reply;
use frank_types::{AssistantContent, AssistantMessage, StopReason, TextContent, Usage};

fn message(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: text.to_owned(),
        })],
        api: "test".to_owned(),
        provider: "test".to_owned(),
        model: "test".to_owned(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: 0,
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}

fn persisted_text(merged: &AssistantMessage) -> String {
    merged
        .content
        .iter()
        .map(|block| match block {
            AssistantContent::Text(text) => text.text.as_str(),
            _ => "",
        })
        .collect()
}

fn main() {
    // Rule: a retry joins the cut prefix only when its first text restates
    // the prefix's last text block; the restated part is not repeated. An
    // exact restatement therefore saves the prefix once.
    let merged = merge_reply(&message("word"), message("word"));
    assert_eq!(persisted_text(&merged), "word");

    // A retry that restates the prefix and carries more continues it: only
    // the part after the restated block is joined.
    let merged = merge_reply(&message("word"), message("word and more"));
    assert_eq!(persisted_text(&merged), "word and more");

    // A retry that does not restate the prefix is a fresh reply. The cut
    // stream's partial text is not glued onto it. Box 210 saved the cut
    // one-word stream "word" followed by the retry "recovered-ok" as
    // "wordrecovered-ok"; the saved answer is now the retry alone.
    let merged = merge_reply(&message("word"), message("recovered-ok"));
    assert_eq!(persisted_text(&merged), "recovered-ok");

    // A retry that does not start with the prefix's text replaces it, even
    // when the retry begins with a space.
    let merged = merge_reply(&message("word"), message(" and more"));
    assert_eq!(persisted_text(&merged), " and more");

    // A prefix that restates itself with more text continues once: the
    // restated "Yes." is not repeated, the new " Yes." is joined.
    let merged = merge_reply(&message("Yes."), message("Yes. Yes."));
    assert_eq!(persisted_text(&merged), "Yes. Yes.");

    // An empty prefix has no last text block to join onto, so the
    // retry stands as the merged text unchanged.
    let mut prefix = message("");
    prefix.content = vec![];
    let merged = merge_reply(&prefix, message("hello"));
    assert_eq!(persisted_text(&merged), "hello");

    println!("merge_reply_check: 6 checks passed");
}
