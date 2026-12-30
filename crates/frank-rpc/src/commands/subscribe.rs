use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::protocol::REPLY_CHARS_MINOR;

/// Asks the daemon to send the panel feed on this connection. Answered by `ServerMsg::Ok`, then
/// the panel document. With `patches` the first document is whole and each change after it is a
/// `ServerMsg::FeedPatch`, the sections and rows that differ from the last document sent; without
/// it every change is a whole `ServerMsg::Feed`. A client sets `patches` only when the daemon's
/// hello names `panel_patch`. `process_list` asks the daemon to read the machine process list for
/// the Devices and Machine figures. The chat sets it only while its column draws Devices, so an idle
/// chat does not walk the process table. The subscription ends with the connection; a daemon that does not
/// know the op answers `Unsupported`, and one that does not know `patches` sends whole documents.
/// With `patches` and `inbox_rows`, a change to the inbox arrives in the patch as the rows added,
/// changed and removed; without `inbox_rows` the patch carries the whole `inbox` section, which is
/// all a client that cannot apply row patches understands. A daemon that does not know `inbox_rows`
/// sends the whole section.
/// With `viewed`, only the lane rows it names carry their `streaming` text. A daemon that does not know
/// `viewed` sends every lane's text. A second `Subscribe` on the connection replaces the first and is
/// answered with the whole document, so a lane added to `viewed` arrives with the text streamed so far.
/// With `viewed` and `reply_chars`, a streaming lane left out of `viewed` carries the end of its text as
/// `reply_rows`. A daemon that does not know `reply_chars` sends none, so [`Subscribe::for_minor`] asks it for
/// every lane's text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Subscribe {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub patches: bool,
    /// Send inbox changes in a patch as rows. Default false: the whole `inbox` section.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inbox_rows: bool,
    /// Read the process list on the device poll. Default false: a client that omits it does not.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub process_list: bool,
    /// The lanes whose reply text the client draws. Absent: every lane's text. Empty: none. A lane
    /// left out still carries `live_reply_tail` while it streams, empty when the text has no line to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewed: Option<BTreeSet<String>>,
    /// How many characters of the end of each streaming reply `viewed` leaves out to send, for a client that
    /// draws it as a few rows. Default 0: none. Without `viewed` every lane carries its whole text, so it adds
    /// nothing.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reply_chars: usize,
}

impl Subscribe {
    /// This request for a daemon whose hello names `minor`. One below [`REPLY_CHARS_MINOR`] ignores `reply_chars`,
    /// so a client that draws the ends of replies asks it for every lane's whole text.
    pub fn for_minor(mut self, minor: u32) -> Self {
        if self.reply_chars > 0 && minor < REPLY_CHARS_MINOR {
            self.viewed = None;
        }
        self
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}
