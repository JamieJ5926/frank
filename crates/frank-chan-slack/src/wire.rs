use anyhow::{Context, Result};
use frank_chan_types::{Account, ChatKind, InboundMessage, Sender, Thread};
use serde_json::{Value, json};

pub enum Envelope {
    Hello,
    Disconnect,
    EventsApi { envelope_id: String, payload: Value },
    Other,
}

pub fn parse(raw: &str) -> Result<Envelope> {
    let value: Value = serde_json::from_str(raw).context("slack socket frame is not JSON")?;
    let envelope_id = value
        .get("envelope_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let envelope = match value.get("type").and_then(Value::as_str) {
        Some("hello") => Envelope::Hello,
        Some("disconnect") => Envelope::Disconnect,
        Some("events_api") => match (envelope_id, value.get("payload")) {
            (Some(envelope_id), Some(payload)) => Envelope::EventsApi {
                envelope_id,
                payload: payload.clone(),
            },
            _ => Envelope::Other,
        },
        _ => Envelope::Other,
    };
    Ok(envelope)
}

pub fn ack(envelope_id: &str) -> String {
    json!({ "envelope_id": envelope_id }).to_string()
}

/// `None` for bot and edited/system events, which would otherwise loop back through `chat.update`.
pub fn to_inbound(payload: &Value, account: &Account) -> Option<InboundMessage> {
    let event = payload.get("event")?;
    if event.get("bot_id").is_some() || event.get("subtype").is_some() {
        return None;
    }
    let channel_type = event.get("channel_type")?.as_str()?;
    let kind = match channel_type {
        "im" => ChatKind::Direct,
        "mpim" | "group" => ChatKind::Group,
        "channel" => ChatKind::Channel,
        _ => return None,
    };
    let user = event.get("user")?.as_str()?;
    let chat = event.get("channel")?.as_str()?;
    let ts = event.get("ts")?.as_str()?;
    let text = event.get("text").and_then(Value::as_str).unwrap_or("");
    let at_ms = parse_ts_ms(ts)?;

    let bot_user_id = payload
        .get("authorizations")
        .and_then(|a| a.get(0))
        .and_then(|a| a.get("user_id"))
        .and_then(Value::as_str);
    let mentioned = event.get("type").and_then(Value::as_str) == Some("app_mention")
        || bot_user_id.is_some_and(|id| text.contains(&format!("<@{id}>")));

    let topic = match event.get("thread_ts").and_then(Value::as_str) {
        Some(thread_ts) => Some(thread_ts.to_owned()),
        None if channel_type != "im" => Some(ts.to_owned()),
        None => None,
    };

    Some(InboundMessage {
        sender: Sender {
            channel: account.channel.clone(),
            account: account.id.clone(),
            id: user.to_owned(),
            name: None,
        },
        thread: Thread {
            chat: chat.to_owned(),
            topic,
        },
        kind,
        message_id: ts.to_owned(),
        text: text.to_owned(),
        mentioned,
        attachments: Vec::new(),
        at_ms,
    })
}

/// Slack `ts` is `seconds.micros`; milliseconds are the seconds plus the first three fraction digits.
fn parse_ts_ms(ts: &str) -> Option<u64> {
    let (secs, fraction) = ts.split_once('.').unwrap_or((ts, ""));
    if !is_digits(secs) || !is_digits(fraction) {
        return None;
    }
    let secs: u64 = secs.parse().ok()?;
    let mut ms = 0u64;
    for (digit, place) in fraction.bytes().take(3).zip([100u64, 10, 1]) {
        ms += u64::from(digit - b'0') * place;
    }
    secs.checked_mul(1000)?.checked_add(ms)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

