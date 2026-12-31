//! The decision inbox's item types and their rules (an earlier issue, layer 1). An item is a question or
//! a decision a session or a lane raises for the user. Times are unix milliseconds.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// What the item asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InboxKind {
    Decision,
    Question,
    Demo,
    Report,
    Setting,
}

/// Who raised the item: the root agent, a session by id, or a lane by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "camelCase")]
pub enum Source {
    Root,
    Session(String),
    Lane(String),
}

/// One answer the user may pick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxOption {
    pub label: String,
    pub note: Option<String>,
}

/// What an attachment shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttachmentKind {
    Video,
    Image,
    File,
}

/// A file the item carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub path: String,
    pub kind: AttachmentKind,
    /// A short caption shown with the file; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// A free-text reply someone added to an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    pub from: String,
    pub text: String,
    pub time: u64,
}

/// Where the item was posted outside the inbox: a chat channel message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mirror {
    pub channel: String,
    pub account: String,
    pub chat: String,
    pub message_id: String,
}

/// Where an item stands. Only `Open` takes an answer; the other three carry when it settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InboxState {
    Open,
    Answered {
        answer: String,
        answered_at: u64,
    },
    Defaulted {
        answer: Option<String>,
        answered_at: u64,
    },
    Dismissed {
        answered_at: u64,
    },
}

/// One inbox item. Its state is flattened into the item's JSON, so `state` sits beside the rest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxItem {
    pub id: String,
    /// The poster's dedupe key. A keyless item has none and is never matched by a post.
    pub key: Option<String>,
    pub kind: InboxKind,
    pub from: Source,
    pub project: String,
    pub title: String,
    pub body: String,
    pub options: Vec<InboxOption>,
    pub default_option: Option<String>,
    /// The ask question this item folded from, by the question's own id; `None` for any other item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    /// Whether the question takes several options. Stored rows without it are single-select.
    #[serde(default)]
    pub multi: bool,
    pub urgent: bool,
    pub decide_by: u64,
    pub attachments: Vec<Attachment>,
    #[serde(flatten)]
    pub state: InboxState,
    pub created: u64,
    pub replies: Vec<Reply>,
    pub mirrors: Vec<Mirror>,
    /// Who closed the item with its answer: the chat session, the portal device or the user.
    /// Absent on items closed before this was recorded, or closed by an expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by: Option<String>,
    /// Why an answer was recorded but not delivered to the chat that asked. Absent when it was
    /// delivered or the item was not answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered: Option<String>,
}

/// What a poster sends. `key` names the item for dedupe; `decide_by_secs` is how long the user has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewItem {
    pub key: Option<String>,
    pub kind: InboxKind,
    pub from: Source,
    pub project: String,
    pub title: String,
    pub body: String,
    pub options: Vec<InboxOption>,
    pub default_option: Option<String>,
    /// The ask question this item folds from, by the question's own id. Absent for any other item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    /// Whether the question takes several options.
    #[serde(default)]
    pub multi: bool,
    pub urgent: bool,
    pub decide_by_secs: Option<u64>,
    pub attachments: Vec<Attachment>,
}

impl InboxItem {
    /// Checks a posted item and makes it `Open`, created at `now`. `id` is the caller's. The
    /// decision time is `now` plus `decide_by_secs` (at least one second), or `default_secs` when
    /// the poster names none. Time is unix milliseconds, so a second is `* 1000`.
    /// Options must have distinct, non-empty labels. An absent `default_option` is no default, with
    /// or without options; a given one needs options and must be a label. A decision or a setting needs
    /// options, and a setting needs the key of the settings entry it changes. A default needs options.
    pub fn new(id: String, new: NewItem, now: u64, default_secs: u64) -> Result<Self, String> {
        if new.title.trim().is_empty() {
            return Err("an inbox item needs a title".to_owned());
        }
        let mut labels = BTreeSet::new();
        for option in &new.options {
            if option.label.trim().is_empty() {
                return Err("an inbox option needs a label".to_owned());
            }
            if !labels.insert(option.label.as_str()) {
                return Err(format!("duplicate option label {:?}", option.label));
            }
        }
        if matches!(new.kind, InboxKind::Decision | InboxKind::Setting) && new.options.is_empty() {
            return Err(format!("a {:?} item needs options", new.kind));
        }
        if new.kind == InboxKind::Setting && new.key.is_none() {
            return Err("a Setting item needs a key: the settings key it changes".to_owned());
        }
        let default_option = match (new.options.is_empty(), new.default_option) {
            (_, None) => None,
            (true, Some(_)) => return Err("a default option needs options".to_owned()),
            (false, Some(default)) => {
                if !labels.contains(default.as_str()) {
                    return Err(format!("default option {default:?} is not an option"));
                }
                Some(default)
            }
        };
        let secs = new.decide_by_secs.unwrap_or(default_secs).max(1);
        let decide_by = now.saturating_add(secs.saturating_mul(1000));
        if decide_by <= now {
            return Err("an inbox item's decide_by must be after it is created".to_owned());
        }
        Ok(Self {
            key: new.key,
            id,
            kind: new.kind,
            from: new.from,
            project: new.project,
            title: new.title,
            body: new.body,
            options: new.options,
            default_option,
            question_id: new.question_id,
            multi: new.multi,
            urgent: new.urgent,
            decide_by,
            attachments: new.attachments,
            state: InboxState::Open,
            created: now,
            replies: Vec::new(),
            mirrors: Vec::new(),
            closed_by: None,
            undelivered: None,
        })
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, InboxState::Open)
    }

    /// Whether `text` may be the user's answer: with options, a non-question item takes only one of
    /// the labels. The rule every answer to the item passes.
    pub fn check_answer(&self, text: &str) -> Result<(), String> {
        if !self.options.is_empty()
            && self.kind != InboxKind::Question
            && !self.options.iter().any(|option| option.label == text)
        {
            return Err(format!("{text:?} is not one of the options"));
        }
        Ok(())
    }

    /// The user's answer, checked by [`InboxItem::check_answer`].
    pub fn answer(&mut self, text: &str, now: u64) -> Result<(), String> {
        self.answer_as(text, None, None, now)
    }

    /// The user's answer, recording who closed it and why a recorded answer could not be
    /// delivered to the chat that asked.
    pub fn answer_as(
        &mut self,
        text: &str,
        by: Option<&str>,
        undelivered: Option<&str>,
        now: u64,
    ) -> Result<(), String> {
        if !self.is_open() {
            return Err("the item is not open".to_owned());
        }
        self.check_answer(text)?;
        self.state = InboxState::Answered {
            answer: text.to_owned(),
            answered_at: now,
        };
        self.closed_by = by.map(str::to_owned);
        self.undelivered = undelivered.map(str::to_owned);
        Ok(())
    }

    /// Reopens an answered item: it drops the answer and is open again with its decision time as it was.
    /// Refused once that time has passed, since an open item past it would default at the next expiry.
    pub fn reopen(&mut self, now: u64) -> Result<(), String> {
        if !matches!(self.state, InboxState::Answered { .. }) {
            return Err("only an answered item can be reopened".to_owned());
        }
        if self.decide_by <= now {
            return Err("the item's decision time has passed".to_owned());
        }
        self.state = InboxState::Open;
        self.closed_by = None;
        self.undelivered = None;
        Ok(())
    }

    /// Settles an open item past its decision time with its default. Anything else is left alone.
    pub fn expire(&mut self, now: u64) {
        if self.is_open() && self.decide_by <= now {
            self.state = InboxState::Defaulted {
                answer: self.default_option.clone(),
                answered_at: now,
            };
        }
    }

    pub fn dismiss(&mut self, now: u64) -> Result<(), String> {
        if !self.is_open() {
            return Err("the item is not open".to_owned());
        }
        self.state = InboxState::Dismissed { answered_at: now };
        Ok(())
    }

    /// Moves the decision time `secs` seconds later.
    pub fn defer(&mut self, secs: u64) -> Result<(), String> {
        if !self.is_open() {
            return Err("the item is not open".to_owned());
        }
        self.decide_by = self.decide_by.saturating_add(secs.saturating_mul(1000));
        Ok(())
    }
}

