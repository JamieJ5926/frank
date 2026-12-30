//! The transcript window: the newest entries of a list that fit a byte budget, so a reply that
//! carries a transcript stays under the record cap. A reply names what it left out with a
//! [`TranscriptWindow`], and a client pages further back with `before_index`.

use std::io::{self, Write};

use anyhow::Result;
use frank_types::Message;
use serde::Serialize;
use serde_json::Value;

use crate::commands::stdio::get_messages::Paging;
use crate::port::{RpcChat, TranscriptView};
use crate::protocol::TranscriptWindow;

/// Counts the bytes written to it and keeps none of them.
#[derive(Default)]
struct Counter(usize);

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The serialized length of each item, in order. An item is measured as it is written, so the
/// list is never copied out as bytes.
pub fn sizes<T: Serialize>(items: &[T]) -> Vec<usize> {
    items
        .iter()
        .map(|item| {
            let mut counter = Counter::default();
            serde_json::to_writer(&mut counter, item)
                .expect("a transcript item serializes to JSON");
            counter.0
        })
        .collect()
}

/// The window over items of the given sizes that ends at `before` (clamped to the list) and holds
/// the newest items that fit `max_bytes`. The newest item is always kept, even when it alone is
/// over budget, so a reply is never empty for a non-empty list.
pub fn newest_fit(sizes: &[usize], before: usize, max_bytes: usize) -> TranscriptWindow {
    let total = sizes.len();
    let before = before.min(total);
    let mut first = before;
    let mut used = 0usize;
    while first > 0 {
        let size = sizes[first - 1];
        if first < before && used + size > max_bytes {
            break;
        }
        used += size;
        first -= 1;
    }
    TranscriptWindow {
        first_index: first,
        total,
        older_bytes: sizes[..first].iter().map(|&size| size as u64).sum(),
        round: false,
    }
}

/// The moment a window of `messages` takes its `round` from: when its first assistant reply began,
/// or the leaf when it holds none.
pub fn round_at_ms(messages: &[Message]) -> i64 {
    messages
        .iter()
        .find_map(|message| match message {
            Message::Assistant(reply) => i64::try_from(reply.timestamp).ok(),
            _ => None,
        })
        .unwrap_or(i64::MAX)
}

/// The budget a request gets: the one it asked for, never over the daemon's own `cap`.
fn budget(asked: Option<usize>, cap: usize) -> usize {
    asked.map_or(cap, |asked| asked.min(cap))
}

/// The newest run of each asked view and its window, as `page` over the whole list would answer
/// with no `before`, building only the runs. `asked` names each view with the budget the request
/// named for it.
pub(crate) fn tail_pages(
    chat: &impl RpcChat,
    asked: &[(TranscriptView, Option<usize>)],
    cap: usize,
) -> Result<Vec<(TranscriptWindow, Value)>> {
    let views: Vec<TranscriptView> = asked.iter().map(|&(view, _)| view).collect();
    let mut windows: Vec<TranscriptWindow> = asked
        .iter()
        .map(|&(_, asked)| newest_fit(&[], 0, budget(asked, cap)))
        .collect();
    let runs = chat.transcript_tails(&views, &mut |number, sizes| {
        windows[number] = newest_fit(sizes, sizes.len(), budget(asked[number].1, cap));
        windows[number].first_index
    })?;
    windows
        .into_iter()
        .zip(runs)
        .zip(views)
        .map(|((mut window, run), view)| {
            if matches!(view, TranscriptView::Messages | TranscriptView::Branch) {
                // `round_at_ms` over messages already built as JSON.
                let at = run
                    .iter()
                    .find(|message| message["role"] == "assistant")
                    .and_then(|reply| reply["timestamp"].as_i64())
                    .unwrap_or(i64::MAX);
                window.round = chat.round_open_at(at)?;
            }
            Ok((window, Value::Array(run)))
        })
        .collect()
}

/// `page` over `messages`, with the window's `round`.
pub(crate) fn message_page<'a>(
    chat: &impl RpcChat,
    messages: &'a [Message],
    paging: Paging,
) -> Result<(TranscriptWindow, &'a [Message])> {
    let (mut window, messages) = page(
        messages,
        paging.before_index,
        paging.max_bytes,
        chat.mirror_max_bytes(),
    );
    window.round = chat.round_open_at(round_at_ms(messages))?;
    Ok((window, messages))
}

/// The window of `items` for a reply, with the slice it carries. `before` is the end the request
/// named (the whole list when absent); `asked` is the budget the request named, and `cap` is the
/// daemon's own budget, which a request cannot raise.
pub fn page<T: Serialize>(
    items: &[T],
    before: Option<usize>,
    asked: Option<usize>,
    cap: usize,
) -> (TranscriptWindow, &[T]) {
    let budget = budget(asked, cap);
    let end = before.unwrap_or(items.len()).min(items.len());
    let window = newest_fit(&sizes(items), end, budget);
    (window, &items[window.first_index..end])
}
