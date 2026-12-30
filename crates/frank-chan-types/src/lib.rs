//! Channel data shapes and the boundary parse of an account's settings. Pure: no I/O, no network.
//!
//! `InboundSink` and `ChannelAdapter` are written fresh. The old Frank analogue of a sink is
//! `SessionIngress` in `crates/frank_ingress/src/lib.rs:14-17` (`admit`, `subscribe`), a different
//! shape, so nothing is lifted.

mod decide;
mod pairing;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub use decide::{Decision, Reason, decide};
pub use pairing::{
    PAIRING_CODE_LEN, PAIRING_MAX_PENDING, PAIRING_TTL_MS, PairingRequest, pairing_code,
};

/// A channel or account id becomes part of a state file name, so it must be one plain name.
/// Refused: empty, whitespace, a control character, a path separator, or `..`.
pub fn check_name(raw: &str) -> Result<()> {
    let bad = raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
        || raw.contains("..");
    if bad {
        bail!(
            "name {raw:?} is empty, or has whitespace, a control character, a path separator or \"..\""
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelId(String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountId(String);

impl ChannelId {
    pub fn new(raw: &str) -> Result<Self> {
        Self::try_from(raw.to_owned())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AccountId {
    pub fn new(raw: &str) -> Result<Self> {
        Self::try_from(raw.to_owned())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ChannelId {
    type Error = anyhow::Error;
    fn try_from(raw: String) -> Result<Self> {
        check_name(&raw)?;
        Ok(Self(raw))
    }
}

impl TryFrom<String> for AccountId {
    type Error = anyhow::Error;
    fn try_from(raw: String) -> Result<Self> {
        check_name(&raw)?;
        Ok(Self(raw))
    }
}

impl From<ChannelId> for String {
    fn from(id: ChannelId) -> Self {
        id.0
    }
}

impl From<AccountId> for String {
    fn from(id: AccountId) -> Self {
        id.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sender {
    pub channel: ChannelId,
    pub account: AccountId,
    /// The messenger's own id; never a display name.
    pub id: String,
    /// Display only, never used for a decision.
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatKind {
    Direct,
    Group,
    Channel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    /// Group, room or DM id.
    pub chat: String,
    /// Telegram topic, Slack thread_ts, Discord thread id.
    pub topic: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    /// A file inside the ingress store, never bytes on the wire.
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundMessage {
    pub sender: Sender,
    pub thread: Thread,
    pub kind: ChatKind,
    pub message_id: String,
    /// Untrusted text.
    pub text: String,
    /// Set by the adapter from the messenger's own mention data.
    pub mentioned: bool,
    pub attachments: Vec<Attachment>,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundMessage {
    pub thread: Thread,
    pub text: String,
    pub reply_to: Option<String>,
    /// Progress updates when `Capabilities::edit` is true.
    pub edit_of: Option<String>,
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub message_id: String,
}

/// A forum post to open for one inbox item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPost {
    /// The forum channel the post goes into.
    pub forum: String,
    /// The post's title. An adapter cuts a title its messenger refuses as too long.
    pub title: String,
    /// The first message of the post, whole. An adapter sends a body its messenger cannot take in one message as several, in order.
    pub body: String,
    /// Tag names the post carries. An adapter maps each name to the forum's own tag.
    pub tags: Vec<String>,
    /// Labels of the options a reply can pick, numbered from 1 in the order given.
    pub options: Vec<String>,
}

/// The post a `NewPost` became: the conversation its replies arrive in, and its first message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostReceipt {
    /// The conversation id: a reply to the post arrives with this as its chat or topic, and messages to the post go here.
    pub chat: String,
    pub message_id: String,
}

/// The state an adapter sets on a post when its inbox item settles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostState {
    /// The forum the post is in.
    pub forum: String,
    /// The post's conversation id, as `PostReceipt::chat`.
    pub chat: String,
    /// The tags the post carries from now on.
    pub tags: Vec<String>,
    /// Whether the post accepts no further replies.
    pub closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkdownFlavour {
    Plain,
    TelegramHtml,
    SlackMrkdwn,
    DiscordMarkdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub edit: bool,
    pub threads: bool,
    pub markdown: MarkdownFlavour,
    /// Telegram's Bot API `text` limit is 4096 characters.
    pub max_length: usize,
    pub typing: bool,
    pub attachments: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DmPolicy {
    #[default]
    Pairing,
    Allowlist,
    Open,
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupPolicy {
    #[default]
    Allowlist,
    Open,
    Disabled,
}

/// One account as the router uses it, after `AccountSettings::into_account` has checked it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub channel: ChannelId,
    pub id: AccountId,
    /// argv whose stdout is the token, as models.md `credentialCommand`.
    pub credential: Vec<String>,
    /// Seconds the credential command may run before it is killed.
    pub credential_timeout_secs: u64,
    pub dm_policy: DmPolicy,
    pub group_policy: GroupPolicy,
    pub allow_from: Vec<String>,
    pub require_mention: bool,
    /// Per sender.
    pub rate_per_min: u32,
    /// Seconds the `rate_per_min` window spans. Never 0.
    pub rate_window_secs: u64,
    /// A prompt that runs longer than this is cancelled.
    pub turn_timeout_secs: u64,
    /// Seconds one pairing-reply window lasts, per channel account and sender. 0 means no cap.
    pub pairing_reply_interval_secs: u64,
    /// Pairing replies allowed in one interval. 0 means no cap.
    pub pairing_reply_count: u32,
    /// Threads the router maps for this account. A new thread past it replaces a mapped one.
    pub max_threads: u32,
    /// Bytes one stdin line may carry, before its line end. A longer line is dropped.
    pub max_line_bytes: u64,
    /// Largest response body, in bytes, an adapter reads from a channel API before it refuses it.
    pub max_response_bytes: usize,
    /// Later starts that send an undelivered reply again before it is dropped. Never 0.
    pub reply_max_resends: u32,
    /// Seconds an undelivered reply is kept before a start drops it. Never 0.
    pub reply_max_age_secs: u64,
}

/// The raw `chan.accounts.<id>` settings table.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountSettings {
    pub channel: String,
    pub credential: Vec<String>,
    /// Seconds the credential command may run before it is killed.
    #[serde(default = "default_credential_timeout_secs")]
    pub credential_timeout_secs: u64,
    #[serde(default)]
    pub dm_policy: DmPolicy,
    #[serde(default)]
    pub group_policy: GroupPolicy,
    #[serde(default)]
    pub allow_from: Vec<String>,
    #[serde(default = "default_require_mention")]
    pub require_mention: bool,
    #[serde(default = "default_rate_per_min")]
    pub rate_per_min: u32,
    #[serde(default = "default_rate_window_secs")]
    pub rate_window_secs: u64,
    #[serde(default = "default_turn_timeout_secs")]
    pub turn_timeout_secs: u64,
    #[serde(default = "default_pairing_reply_interval_secs")]
    pub pairing_reply_interval_secs: u64,
    #[serde(default = "default_pairing_reply_count")]
    pub pairing_reply_count: u32,
    #[serde(default = "default_max_threads")]
    pub max_threads: u32,
    #[serde(default = "default_max_line_bytes")]
    pub max_line_bytes: u64,
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: usize,
    #[serde(default = "default_reply_max_resends")]
    pub reply_max_resends: u32,
    #[serde(default = "default_reply_max_age_secs")]
    pub reply_max_age_secs: u64,
}

fn default_require_mention() -> bool {
    true
}

fn default_rate_per_min() -> u32 {
    20
}

fn default_rate_window_secs() -> u64 {
    60
}

fn default_turn_timeout_secs() -> u64 {
    300
}

fn default_pairing_reply_interval_secs() -> u64 {
    60
}

fn default_pairing_reply_count() -> u32 {
    1
}

fn default_max_response_bytes() -> usize {
    1_048_576
}

fn default_reply_max_resends() -> u32 {
    5
}

fn default_reply_max_age_secs() -> u64 {
    86400
}

fn default_credential_timeout_secs() -> u64 {
    30
}

fn default_max_threads() -> u32 {
    1000
}

fn default_max_line_bytes() -> u64 {
    65536
}

impl AccountSettings {
    pub fn into_account(self, id: &str) -> Result<Account> {
        let key = format!("chan.accounts.{id}");
        let id = AccountId::new(id).map_err(|e| anyhow::anyhow!("{key}: {e}"))?;
        let channel = ChannelId::new(&self.channel).map_err(|e| anyhow::anyhow!("{key}: {e}"))?;
        if self.credential.first().is_none_or(String::is_empty) {
            bail!("{key}: credential needs an argv whose first word is not empty");
        }
        if self.dm_policy == DmPolicy::Open && !self.allow_from.iter().any(|a| a == "*") {
            bail!("{key}: dmPolicy open needs \"*\" in allowFrom");
        }
        if self.rate_window_secs == 0 {
            bail!("{key}: rateWindowSecs must be at least 1");
        }
        if self.turn_timeout_secs == 0 {
            bail!("{key}: turnTimeoutSecs must be at least 1");
        }
        if self.credential_timeout_secs == 0 {
            bail!("{}: credentialTimeoutSecs must be at least 1", key);
        }
        if self.max_threads == 0 {
            bail!("{key}: maxThreads must be at least 1");
        }
        if self.max_line_bytes == 0 {
            bail!("{key}: maxLineBytes must be at least 1");
        }
        if self.max_response_bytes == 0 {
            bail!("{key}: maxResponseBytes must be at least 1");
        }
        if self.reply_max_resends == 0 {
            bail!("{key}: replyMaxResends must be at least 1");
        }
        if self.reply_max_age_secs == 0 {
            bail!("{key}: replyMaxAgeSecs must be at least 1");
        }
        Ok(Account {
            channel,
            id,
            credential: self.credential,
            credential_timeout_secs: self.credential_timeout_secs,
            dm_policy: self.dm_policy,
            group_policy: self.group_policy,
            allow_from: self.allow_from,
            require_mention: self.require_mention,
            rate_per_min: self.rate_per_min,
            rate_window_secs: self.rate_window_secs,
            turn_timeout_secs: self.turn_timeout_secs,
            pairing_reply_interval_secs: self.pairing_reply_interval_secs,
            pairing_reply_count: self.pairing_reply_count,
            max_threads: self.max_threads,
            max_line_bytes: self.max_line_bytes,
            max_response_bytes: self.max_response_bytes,
            reply_max_resends: self.reply_max_resends,
            reply_max_age_secs: self.reply_max_age_secs,
        })
    }
}

pub type ChanFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait InboundSink: Send + Sync {
    fn deliver(&self, msg: InboundMessage) -> ChanFuture<'_, Result<()>>;
}

pub trait ChannelAdapter: Send + Sync {
    fn id(&self) -> &ChannelId;
    fn capabilities(&self) -> &Capabilities;
    /// Runs until cancelled. Calls `sink.deliver` once per inbound message.
    fn receive<'a>(
        &'a self,
        account: &'a Account,
        sink: &'a dyn InboundSink,
    ) -> ChanFuture<'a, Result<()>>;
    fn send<'a>(
        &'a self,
        account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>>;
    fn typing<'a>(
        &'a self,
        _account: &'a Account,
        _thread: &'a Thread,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Opens a forum post for an inbox item. A channel with no forum posts refuses.
    fn open_post<'a>(
        &'a self,
        _account: &'a Account,
        _post: NewPost,
    ) -> ChanFuture<'a, Result<PostReceipt>> {
        Box::pin(async move { bail!("the {} channel has no forum posts", self.id().as_str()) })
    }

    /// Sets a forum post's tags and whether it is closed. A channel with no forum posts refuses.
    fn set_post_state<'a>(
        &'a self,
        _account: &'a Account,
        _state: PostState,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move { bail!("the {} channel has no forum posts", self.id().as_str()) })
    }
}

/// Sender ids approved by pairing, per account. They admit direct messages only; a group admits by `allow_from` alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowStore {
    pub approved: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ThreadKey {
    pub channel: ChannelId,
    pub account: AccountId,
    pub chat: String,
    pub topic: Option<String>,
}

/// Thread key to the daemon session id it opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadMap(pub BTreeMap<ThreadKey, String>);
