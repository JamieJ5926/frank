//! Prompt-cache markers shared by the providers that send `cache_control`.
//!
//! `none` writes no marker; otherwise the marker is `{type: "ephemeral"}`, with `ttl: "1h"` only
//! for `long` when the row supports long retention.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::io;

use frank_types::{Context, PrefixSlot};
use serde::{Deserialize, Serialize};

/// Anthropic accepts at most four `cache_control` blocks per request. A row's `maxCacheBreakpoints` replaces this.
pub const DEFAULT_MAX_BREAKPOINTS: usize = 4;

/// How long a cached prefix lives, from the `cacheRetention` setting or the row's `cacheRetention`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    #[default]
    Short,
    Long,
    None,
}

/// The `cacheRetention` and `cacheMessageWindow` settings, read per request. A `None` retention is
/// unset, so the row decides ([`retention`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheOptions {
    pub retention: Option<CacheRetention>,
    /// Most recent user messages that receive a marker. Anthropic-messages rows only; openai-completions rows ignore it.
    pub message_window: usize,
}

/// The retention one request uses: the `cacheRetention` setting when it is set, else the row's own
/// `cacheRetention`, else the credential's default.
///
/// A Claude subscription login keeps the one-hour window, because a subscription seat's own client
/// does, so an idle gap costs the messages since the last turn instead of the whole
/// prompt: on a 400k-token conversation, one gap past five minutes re-bills every token of it. An
/// API key takes the five-minute window, whose write bills at 1.25x input against the one-hour
/// window's 2x, and which pays off only when the next turn arrives inside five minutes.
pub fn retention(
    setting: Option<CacheRetention>,
    row: Option<CacheRetention>,
    subscription_login: bool,
    supports_long: bool,
) -> CacheRetention {
    if let Some(retention) = setting.or(row) {
        return retention;
    }
    if subscription_login && supports_long {
        CacheRetention::Long
    } else {
        CacheRetention::Short
    }
}

/// The `cache_control` object a marked block carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<&'static str>,
}

/// The marker for `retention`, or `None` when it is `none`. `supports_long` is the row's
/// `supportsLongCacheRetention`; a `long` request without it falls back to the short marker.
pub fn cache_control(retention: CacheRetention, supports_long: bool) -> Option<CacheControl> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Short => Some(CacheControl {
            kind: "ephemeral",
            ttl: None,
        }),
        CacheRetention::Long => Some(CacheControl {
            kind: "ephemeral",
            ttl: supports_long.then_some("1h"),
        }),
    }
}

/// One piece of a request's cacheable prefix, reduced to a digest of its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixPart {
    pub slot: PrefixSlot,
    pub digest: u64,
}

/// The ordered pieces of one request's cacheable prefix: the model, the system prompt, then each
/// tool definition, then each message. Two requests hit the same cache when every piece of the
/// previous request repeats unchanged at the same position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachePrefix {
    parts: Vec<PrefixPart>,
}

impl CachePrefix {
    /// The prefix of the request `context` describes, sent to `model` (api, provider, id), in the order it lists them.
    pub fn of(context: &Context, model: (&str, &str, &str)) -> Self {
        Self::default().advance(context, model).0
    }

    /// Advances this prefix to the request `context` describes, sent to `model` (api, provider, id),
    /// rewriting `parts` in place. Returns the new prefix and the first piece of the old one that the
    /// new one does not repeat unchanged, or the piece it stops short of. Head pieces (model, system,
    /// tools) are always recomputed. Message digests before the first mismatch are kept, not hashed
    /// again. Callers that rewrite an earlier message must drop the old prefix first; this does not
    /// detect an in-place edit.
    pub fn advance(
        mut self,
        context: &Context,
        model: (&str, &str, &str),
    ) -> (Self, Option<PrefixSlot>) {
        let mut head = vec![
            PrefixPart {
                slot: PrefixSlot::Model,
                digest: digest(&model),
            },
            PrefixPart {
                slot: PrefixSlot::System,
                digest: digest(&context.system_prompt),
            },
        ];
        head.extend(
            context
                .tools
                .iter()
                .flatten()
                .enumerate()
                .map(|(index, tool)| PrefixPart {
                    slot: PrefixSlot::Tool { index },
                    digest: digest(tool),
                }),
        );
        let head_len = head.len();
        // Parts before `kept` repeat the old prefix unchanged, so they are never rewritten.
        let kept = match self.parts.get(..head_len) {
            Some(old_head) if old_head == head.as_slice() => {
                head_len
                    + self.parts[head_len..]
                        .iter()
                        .zip(&context.messages)
                        .enumerate()
                        .take_while(|(index, (part, _))| {
                            part.slot == PrefixSlot::Message { index: *index }
                        })
                        .count()
            }
            _ => 0,
        };
        let fresh = head.into_iter().skip(kept).chain(
            context
                .messages
                .iter()
                .enumerate()
                .skip(kept.saturating_sub(head_len))
                .map(|(index, message)| PrefixPart {
                    slot: PrefixSlot::Message { index },
                    digest: digest(message),
                }),
        );
        let mut divergence = None;
        let mut position = kept;
        for part in fresh {
            match self.parts.get_mut(position) {
                Some(old) => {
                    if divergence.is_none() && *old != part {
                        divergence = Some(old.slot);
                    }
                    *old = part;
                }
                None => self.parts.push(part),
            }
            position += 1;
        }
        if divergence.is_none() {
            divergence = self.parts.get(position).map(|old| old.slot);
        }
        self.parts.truncate(position);
        (self, divergence)
    }
}

/// Writes each serialized chunk straight into the hasher, so a piece needs no buffer of its own.
struct HashWriter<'a>(&'a mut DefaultHasher);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Digests the serialized bytes of one piece.
fn digest<T: Serialize>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    // These types cannot fail to serialize; the marker keeps this arm total.
    if serde_json::to_writer(HashWriter(&mut hasher), value).is_err() {
        hasher.write(b"frank:unserializable");
    }
    hasher.finish()
}
