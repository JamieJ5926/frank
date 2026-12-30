use std::borrow::Cow;

use frank_session::session::entries::{CallEntry, SessionEntry};
use frank_types::Message;

/// The call entries of `entries`, each with its turn. `turns` holds the turns opened so far and is
/// updated as the walk passes a message. A message opens a turn when it is a user or custom message, or
/// the session's first message, as `usage::detail` counts them. A call before any turn has none.
pub(super) fn call_turns<'a, 'b>(
    entries: &'a [Cow<'a, SessionEntry>],
    turns: &'b mut i64,
) -> impl Iterator<Item = (&'a CallEntry, Option<i64>)> + 'b
where
    'a: 'b,
{
    entries.iter().filter_map(move |entry| match &**entry {
        SessionEntry::Message(message) => {
            if *turns == 0 || matches!(message.message, Message::User(_) | Message::Custom(_)) {
                *turns += 1;
            }
            None
        }
        SessionEntry::Call(call) => Some((call, (*turns > 0).then_some(*turns))),
        _ => None,
    })
}
