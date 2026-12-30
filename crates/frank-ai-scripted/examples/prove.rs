#![allow(unused_crate_dependencies)]
//! Runtime proof for the scripted provider's fixture shapes, driven through the public provider
//! API (`install`, then `frank_ai::stream::stream` on a catalog row) in its own process, because
//! the script is read once per process.
//!
//! `prove keyed`: the fixture `{"lane:lane-a":[A1,A2],"lane:lane-b":[B1,B2],"scripted-1":[F]}`
//! serves two lanes on one model. Both requests are in flight together (reply pause set, lane-b
//! launched while lane-a is still pausing) and lane-b, launched second, finishes first because
//! lane-a's long A1 streams over many deltas. Each lane must still draw its own first reply.
//! `prove unkeyed`: `{"scripted-1":[U1,U2,U3]}` answers U1, U2, U3 in order, with the second
//! request carrying a conversation key no `lane:` entry names (the model-reel fallback).

use std::path::Path;

use frank_ai::cache::{CacheOptions, CacheRetention};
use frank_ai::catalog::{self, ModelRow};
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_ai::stream::StreamOptions;
use frank_types::{
    AssistantContent, Context, Ledger, Message, Purpose, ThinkingLevel, UserMessage,
    UserMessageContent, prompt_cache_key,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const MODEL: &str = "scripted/scripted-1";

/// One fixture reply, with exactly the fields a scripted `AssistantMessage` JSON carries.
fn message(text: String) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "api": "scripted",
        "provider": "scripted",
        "model": "scripted-1",
        "usage": {"input": 1, "output": 1, "totalTokens": 2},
        "stopReason": "stop",
        "timestamp": 1,
    })
}

fn options() -> StreamOptions {
    StreamOptions {
        cache: CacheOptions {
            retention: Some(CacheRetention::None),
            message_window: 0,
        },
        idle: IdleTimeout::from_millis(0),
        stream_event_max_bytes: 1 << 20,
        thinking: Default::default(),
        json_object: false,
        fast_mode: false,
    }
}

/// One request on `row` with the given conversation key; answers with its reply's first text.
async fn ask(row: ModelRow, conversation_key: Option<u64>) -> Result<String, String> {
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: UserMessageContent::Text("prove".to_owned()),
            timestamp: 1,
        })],
        conversation_key,
        ..Default::default()
    };
    let mut calls = Vec::new();
    let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
    let reply = frank_ai::stream::stream(
        Endpoint {
            row: &row,
            account: None,
        },
        options(),
        &context,
        ThinkingLevel::Off,
        &CancellationToken::new(),
        &mut ledger,
        &mut |_| {},
    )
    .await
    .map_err(|err| format!("{err:#}"))?;
    reply
        .content
        .iter()
        .find_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .ok_or_else(|| "reply carries no text".to_owned())
}

fn fail(message: &str) -> ! {
    eprintln!("PROVE-FAIL: {message}");
    std::process::exit(1);
}

async fn keyed(row: ModelRow) {
    let key_a = prompt_cache_key(Some("lane-a"));
    let key_b = prompt_cache_key(Some("lane-b"));
    let lane_a = tokio::task::spawn_local(ask(row.clone(), key_a));
    // Let lane-a enter its reply pause (its request is already counted) before lane-b launches,
    // so the two requests are genuinely in flight together on one model.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let lane_b = tokio::task::spawn_local(ask(row, key_b));
    let mut first_finished = None;
    loop {
        if first_finished.is_none() && lane_b.is_finished() {
            first_finished = Some("lane-b");
        }
        if first_finished.is_none() && lane_a.is_finished() {
            first_finished = Some("lane-a");
        }
        if lane_a.is_finished() && lane_b.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let text_a = lane_a
        .await
        .map_err(|err| err.to_string())
        .and_then(|text| text)
        .unwrap_or_else(|err| fail(&format!("lane-a request failed: {err}")));
    let text_b = lane_b
        .await
        .map_err(|err| err.to_string())
        .and_then(|text| text)
        .unwrap_or_else(|err| fail(&format!("lane-b request failed: {err}")));
    println!("COMPLETION-FIRST: {}", first_finished.unwrap_or("none"));
    println!(
        "LANE-A: {} ({} bytes)",
        &text_a[..text_a.len().min(40)],
        text_a.len()
    );
    println!("LANE-B: {text_b}");
    if !text_a.starts_with("A1") {
        fail(&format!("lane-a drew {text_a:.40}, expected its own A1"));
    }
    if text_b != "B1" {
        fail(&format!("lane-b drew {text_b:.40}, expected its own B1"));
    }
    println!("PROVE-KEYED-OK");
}

async fn unkeyed(row: ModelRow) {
    let unrelated = prompt_cache_key(Some("unrelated"));
    let keys = [None, unrelated, None];
    let expected = ["U1", "U2", "U3"];
    for (index, (key, want)) in keys.into_iter().zip(expected).enumerate() {
        let text = ask(row.clone(), key)
            .await
            .unwrap_or_else(|err| fail(&format!("request {} failed: {err}", index + 1)));
        println!("UNKEYED-{}: {text}", index + 1);
        if text != want {
            fail(&format!(
                "request {} drew {text:.40}, expected {want}",
                index + 1
            ));
        }
    }
    println!("PROVE-UNKEYED-OK");
}

fn main() {
    // A file fixture inherited from the shell would win over the one set below; clear the slate.
    // SAFETY: single-threaded at process start, before any spawn.
    unsafe {
        std::env::remove_var("FRANK_SCRIPTED_REPLIES_FILE");
        std::env::remove_var("FRANK_SCRIPTED_REPLY_PAUSE_MS");
        std::env::remove_var("FRANK_SCRIPTED_DELTA_PAUSE_MS");
    }
    let mode = std::env::args().nth(1).unwrap_or_default();
    let fixture = match mode.as_str() {
        // A1 is long on purpose: at 160 bytes per delta (lib.rs STREAM_CHUNK) under the delta
        // pause below it streams for ~1s after the shared reply pause, so lane-b (launched
        // second) completes first while lane-a is still streaming.
        "keyed" => {
            // SAFETY: single-threaded at process start, before any spawn.
            unsafe {
                std::env::set_var("FRANK_SCRIPTED_REPLY_PAUSE_MS", "250");
                std::env::set_var("FRANK_SCRIPTED_DELTA_PAUSE_MS", "30");
            }
            json!({
                "lane:lane-a": [
                    message(format!("A1{}", "x".repeat(160 * 30))),
                    message("A2".to_owned()),
                ],
                "lane:lane-b": [message("B1".to_owned()), message("B2".to_owned())],
                "scripted-1": [message("F".to_owned())],
            })
        }
        "unkeyed" => json!({
            "scripted-1": [
                message("U1".to_owned()),
                message("U2".to_owned()),
                message("U3".to_owned()),
            ],
        }),
        _ => {
            eprintln!("usage: prove keyed|unkeyed");
            std::process::exit(2);
        }
    };
    // Set before the first request: the script and both pauses are read once per process.
    // SAFETY: single-threaded at process start, before any spawn.
    unsafe {
        std::env::set_var("FRANK_SCRIPTED_REPLIES", fixture.to_string());
    }
    frank_ai_scripted::install().unwrap_or_else(|err| fail(&format!("install failed: {err:#}")));
    let agent_dir = std::env::temp_dir().join("frank-ai-scripted-prove");
    let rows = catalog::load_merged(Path::new(&agent_dir))
        .unwrap_or_else(|err| fail(&format!("catalog load failed: {err:#}")));
    let row = catalog::find_in_rows(&rows, MODEL)
        .unwrap_or_else(|err| fail(&format!("catalog row missing: {err:#}")));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap_or_else(|err| fail(&format!("runtime failed: {err}")));
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        match mode.as_str() {
            "keyed" => keyed(row).await,
            _ => unkeyed(row).await,
        }
    });
}
