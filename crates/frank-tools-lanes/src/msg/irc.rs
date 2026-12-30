//! `irc:relay` rows: one per delivered direct send and one per channel post, journaled in the
//! sending session.
//!
//! Source: old Frank `crates/frank_chat/src/orchestration/state_roster.rs@b134a9536`
//! (`journal_irc_relay`), called from `crates/frank_chat/src/hub.rs:461` and
//! `crates/frank_chat/src/orchestration/state_send.rs:45,200`. The content JSON keeps old Frank's
//! keys exactly: `id`, `from`, `to`, `body`, `reply_to` (string or null) and `ts_ms` (number). A
//! channel post adds `channel` (`name`, and `room` outside the default room). The
//! recall side is `sidebar::IrcRelay::parse` into a `ChatLine`, from the IRC tab's feed.

use anyhow::Result;
use frank_panel_wire::IrcChannel;

use frank_session::session::store::SessionManager;

/// The `customType` this journal writes and the IRC tab's feed matches.
pub const CUSTOM_TYPE: &str = "irc:relay";

/// The `content` of one `irc:relay` row.
#[derive(serde::Serialize)]
pub struct IrcRelay {
    pub id: String,
    pub from: String,
    pub to: String,
    pub body: String,
    pub reply_to: Option<String>,
    pub ts_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<IrcChannel>,
}

/// The channel an `irc:relay` row's `content` names; `None` for a direct message.
pub fn channel(content: &str) -> Option<IrcChannel> {
    #[derive(serde::Deserialize)]
    struct Posted {
        channel: Option<IrcChannel>,
    }
    serde_json::from_str::<Posted>(content).ok()?.channel
}

/// Journal one delivered hub send as an `irc:relay` entry in the sending session. `id` is the
/// id `Hub::note` returned for this send, so the IRC tab does not draw it twice. For a
/// post to `channel`, `to` is the channel's name. Returns the entry id.
pub fn journal(
    session: &mut SessionManager,
    id: &str,
    from: &str,
    to: &str,
    body: &str,
    reply_to: Option<String>,
    channel: Option<IrcChannel>,
) -> Result<String> {
    let ts_ms = frank_types::now_ms();
    let content = serde_json::to_string(&IrcRelay {
        id: id.to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
        body: body.to_owned(),
        reply_to,
        ts_ms,
        channel,
    })?;
    session.append_custom(CUSTOM_TYPE, &content)
}
