use frank_types::inbox::NewItem;
use serde::{Deserialize, Serialize};

/// One call on the decision inbox. `List` answers the open items, or every item when `all` is set.
/// `Defer` moves an item's decision time `secs` later, or by the configured default when none is named.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "camelCase")]
pub enum InboxCall {
    List { all: bool },
    Show { item: String },
    Add { new: NewItem },
    /// Holds a reminder in the daemon: after `secs` it posts `text` to the inbox and runs the
    /// notify command. Answered with no items at once.
    Remind { secs: u64, text: String },
    /// Answers an open item. `answer` is the single option label or free text; `selected` names the ticked
    /// option labels of a multi-select question. An old client's call decodes with `selected` empty.
    /// `by` names who closed it, such as a chat session or the portal device; an old client sends none.
    Answer {
        item: String,
        #[serde(default)]
        answer: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        selected: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// Reopens an answered item: it is open again, its answer dropped. Answered with the item.
    Reopen { item: String },
    Defer { item: String, secs: Option<u64> },
    Dismiss { item: String },
}

/// One inbox call, answered by `ServerMsg::Inbox` with the items the call touched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Inbox {
    pub call: InboxCall,
}
