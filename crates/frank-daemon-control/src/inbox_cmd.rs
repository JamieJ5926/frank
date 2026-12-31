// Source: cd5a1377ec8:crates/frank-modes/src/inbox_cmd.rs
//! `frank inbox`: the decision inbox's verbs, one call each on the running daemon (an earlier issue,
//! layer 1). The item rules live in `frank_types::inbox`, the store and the calls in
//! `frank-daemon::inbox`.
//!
//! A verb connects to a daemon that is already running and never starts one. `frank daemon send`
//! starts one; this does not. The exception is `remind`, which starts the daemon through
//! `Daemon::client` when `daemon.autoStart` is on, because the daemon holds the timer.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Local, TimeZone};
use frank_config::app;
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::commands::inbox::InboxCall;
use frank_settings::inbox::InboxSettings;
use frank_types::inbox::{
    Attachment, AttachmentKind, InboxItem, InboxKind, InboxOption, InboxState, NewItem, Source,
};

use crate::daemon_out;
use crate::session_ctl::{Daemon, daemon, json_line, wrote};

/// What `frank inbox add` posts, as the CLI parsed it. `video`, `image` and `file` are paths.
pub struct Add<'a> {
    pub kind: &'a str,
    pub title: &'a str,
    pub body: Option<&'a str>,
    /// Each is `LABEL` or `LABEL=NOTE`.
    pub options: &'a [String],
    pub default: Option<&'a str>,
    pub decide_by: Option<Duration>,
    pub urgent: bool,
    pub key: Option<&'a str>,
    pub project: Option<&'a str>,
    pub video: &'a [String],
    pub image: &'a [String],
    pub file: &'a [String],
    pub json: bool,
}

/// `frank inbox add`: posts an item from the root and prints it.
pub async fn add(trust_override: Option<bool>, item: &Add<'_>) -> Result<()> {
    let mut attachments = Vec::new();
    for (paths, kind) in [
        (item.video, AttachmentKind::Video),
        (item.image, AttachmentKind::Image),
        (item.file, AttachmentKind::File),
    ] {
        for path in paths {
            attachments.push(attachment(path, kind)?);
        }
    }
    let options: Vec<InboxOption> = item.options.iter().map(|text| option_of(text)).collect();
    // Without `--default`, the deadline takes the first option.
    let default_option = item
        .default
        .map(str::to_owned)
        .or_else(|| options.first().map(|option| option.label.clone()));
    let new = NewItem {
        key: item.key.map(str::to_owned),
        kind: kind_of(item.kind)?,
        from: Source::Root,
        project: item.project.unwrap_or_default().to_owned(),
        title: item.title.to_owned(),
        body: item.body.unwrap_or_default().to_owned(),
        options,
        default_option,
        question_id: None,
        multi: false,
        urgent: item.urgent,
        decide_by_secs: item.decide_by.map(|duration| duration.as_secs()),
        attachments,
    };
    let posted = one(call(trust_override, InboxCall::Add { new }).await?)?;
    print_item(&posted, item.json)
}

/// `frank inbox list`: the open items, or every item with `all`. `json` prints the array.
pub async fn list(trust_override: Option<bool>, all: bool, json: bool) -> Result<()> {
    let items = call(trust_override, InboxCall::List { all }).await?;
    if json {
        return wrote(json_line(&items));
    }
    print_lines(items.iter().map(list_line))
}

/// `frank inbox show`: one item's fields, options, attachments, answer, replies and mirrors.
pub async fn show(trust_override: Option<bool>, id: &str, json: bool) -> Result<()> {
    let item = one(call(
        trust_override,
        InboxCall::Show {
            item: id.to_owned(),
        },
    )
    .await?)?;
    if json {
        return wrote(json_line(&item));
    }
    print_lines(show_lines(&item))
}

/// `frank inbox answer`: answers an open item with `text`.
pub async fn answer(
    trust_override: Option<bool>,
    id: &str,
    text: &str,
    by: Option<&str>,
) -> Result<()> {
    call(
        trust_override,
        InboxCall::Answer {
            item: id.to_owned(),
            answer: text.to_owned(),
            selected: Vec::new(),
            by: by.map(str::to_owned),
        },
    )
    .await?;
    wrote(daemon_out::line(format_args!("answered {id}")))
}

/// `frank inbox reopen`: reopens an answered item, the undo of `frank inbox answer`.
pub async fn reopen(trust_override: Option<bool>, id: &str) -> Result<()> {
    call(
        trust_override,
        InboxCall::Reopen {
            item: id.to_owned(),
        },
    )
    .await?;
    wrote(daemon_out::line(format_args!("reopened {id}")))
}

/// `frank inbox defer`: moves an open item's decision time `duration` later, or by the configured
/// default when none is given.
pub async fn defer(
    trust_override: Option<bool>,
    id: &str,
    duration: Option<Duration>,
) -> Result<()> {
    let item = one(call(
        trust_override,
        InboxCall::Defer {
            item: id.to_owned(),
            secs: duration.map(|duration| duration.as_secs()),
        },
    )
    .await?)?;
    wrote(daemon_out::line(format_args!(
        "deferred {id} to {}",
        local_time(item.decide_by)
    )))
}

/// `frank inbox dismiss`: dismisses an open item without an answer.
pub async fn dismiss(trust_override: Option<bool>, id: &str) -> Result<()> {
    call(
        trust_override,
        InboxCall::Dismiss {
            item: id.to_owned(),
        },
    )
    .await?;
    wrote(daemon_out::line(format_args!("dismissed {id}")))
}

/// `frank inbox open`: runs the program on attachment `index` of the item. The program is
/// `inbox.openCommand`, or `share.openCommand` when that is empty. `open_with` runs it on the path.
pub async fn open(
    trust_override: Option<bool>,
    id: &str,
    index: usize,
    open_with: fn(&str, &Path) -> Result<(), String>,
) -> Result<()> {
    let (daemon, mut client) = connect(trust_override).await?;
    let item = one(client
        .inbox(InboxCall::Show {
            item: id.to_owned(),
        })
        .await?)?;
    let attachment = item
        .attachments
        .get(index)
        .ok_or_else(|| anyhow!("no attachment {index}"))?;
    let configured = &daemon
        .setup
        .loaded
        .settings
        .get::<InboxSettings>()
        .open_command;
    let program = if configured.is_empty() {
        app::load(frank_theme::chat_theme::reject_moved_keys)?.share.open_command
    } else {
        configured.clone()
    };
    open_with(&program, Path::new(&attachment.path)).map_err(|error| anyhow!(error))
}

/// The running daemon and a client on its socket. Unlike `Daemon::client`, nothing starts the
/// daemon: a daemon that is not running is the error.
async fn connect(trust_override: Option<bool>) -> Result<(Daemon, UnixClient)> {
    let daemon = daemon(trust_override)?;
    let socket = daemon.socket();
    let client = UnixClient::connect(&socket)
        .await
        .map_err(|error| match error {
            ClientError::NotRunning => anyhow!(
                "daemon not running on {}; start it with `frank daemon start`",
                socket.display()
            ),
            other => anyhow!("connect to daemon on {}: {other}", socket.display()),
        })?;
    Ok((daemon, client))
}

/// `frank inbox remind`: the daemon holds the timer, then posts a report item titled `text`.
/// Prints nothing. A pending reminder is saved in the inbox file and survives a daemon restart.
pub async fn remind(trust_override: Option<bool>, secs: u64, text: &str) -> Result<()> {
    let mut client = daemon(trust_override)?.client().await?;
    client
        .inbox(InboxCall::Remind {
            secs,
            text: text.to_owned(),
        })
        .await?;
    Ok(())
}

/// One inbox call on the running daemon, answered with the items it touched.
async fn call(trust_override: Option<bool>, call: InboxCall) -> Result<Vec<InboxItem>> {
    let (_, mut client) = connect(trust_override).await?;
    Ok(client.inbox(call).await?)
}

fn one(items: Vec<InboxItem>) -> Result<InboxItem> {
    items
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("the daemon answered with no item"))
}

fn print_item(item: &InboxItem, json: bool) -> Result<()> {
    if json {
        return wrote(json_line(item));
    }
    print_lines([list_line(item)])
}

fn print_lines(lines: impl IntoIterator<Item = String>) -> Result<()> {
    wrote(lines.into_iter().try_for_each(daemon_out::line))
}

/// `ID  STATE  KIND  TITLE`, and for an open item the default and the decision time after it.
fn list_line(item: &InboxItem) -> String {
    let line = format!(
        "{}  {}  {}  {}",
        item.id,
        state_name(&item.state),
        kind_name(item.kind),
        item.title
    );
    if item.is_open() {
        format!(
            "{line}  default: {}  decide by: {}",
            item.default_option.as_deref().unwrap_or("-"),
            local_time(item.decide_by)
        )
    } else {
        line
    }
}

fn show_lines(item: &InboxItem) -> Vec<String> {
    let mut lines = vec![
        format!("id: {}", item.id),
        format!("key: {}", item.key.as_deref().unwrap_or("")),
        format!("state: {}", state_name(&item.state)),
        format!("kind: {}", kind_name(item.kind)),
        format!("from: {}", source_of(&item.from)),
        format!("project: {}", item.project),
        format!("title: {}", item.title),
        format!("body: {}", item.body),
        format!("urgent: {}", item.urgent),
        format!("default: {}", item.default_option.as_deref().unwrap_or("-")),
        format!("decide by: {}", local_time(item.decide_by)),
        format!("created: {}", local_time(item.created)),
    ];
    if let Some(at) = settled_at(&item.state) {
        lines.push(format!("settled: {}", local_time(at)));
    }
    if let Some(answer) = answer_of(&item.state) {
        lines.push(format!("answer: {answer}"));
    }
    lines.extend(item.options.iter().map(|option| match &option.note {
        Some(note) => format!("option: {}: {note}", option.label),
        None => format!("option: {}", option.label),
    }));
    lines.extend(
        item.attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                format!(
                    "attachment {index}: {} {}",
                    attachment_kind_name(attachment.kind),
                    attachment.path
                )
            }),
    );
    lines.extend(item.replies.iter().map(|reply| {
        format!(
            "reply from {} at {}: {}",
            reply.from,
            local_time(reply.time),
            reply.text
        )
    }));
    lines.extend(item.mirrors.iter().map(|mirror| {
        format!(
            "mirror: {} {} {} {}",
            mirror.channel, mirror.account, mirror.chat, mirror.message_id
        )
    }));
    lines
}

fn kind_of(name: &str) -> Result<InboxKind> {
    Ok(match name {
        "decision" => InboxKind::Decision,
        "question" => InboxKind::Question,
        "demo" => InboxKind::Demo,
        "report" => InboxKind::Report,
        "setting" => InboxKind::Setting,
        other => bail!("unknown inbox kind {other}"),
    })
}

/// `LABEL` or `LABEL=NOTE`.
fn option_of(text: &str) -> InboxOption {
    match text.split_once('=') {
        Some((label, note)) => InboxOption {
            label: label.to_owned(),
            note: Some(note.to_owned()),
        },
        None => InboxOption {
            label: text.to_owned(),
            note: None,
        },
    }
}

/// The path as the daemon stores it: absolute, since the daemon and any later `open` may run in
/// another directory.
fn attachment(path: &str, kind: AttachmentKind) -> Result<Attachment> {
    let absolute = std::path::absolute(path).with_context(|| format!("resolving {path}"))?;
    let text = absolute
        .to_str()
        .with_context(|| format!("{} is not UTF-8", absolute.display()))?;
    Ok(Attachment {
        path: text.to_owned(),
        kind,
        caption: None,
    })
}

fn state_name(state: &InboxState) -> &'static str {
    match state {
        InboxState::Open => "open",
        InboxState::Answered { .. } => "answered",
        InboxState::Defaulted { .. } => "defaulted",
        InboxState::Dismissed { .. } => "dismissed",
    }
}

fn settled_at(state: &InboxState) -> Option<u64> {
    match state {
        InboxState::Open => None,
        InboxState::Answered { answered_at, .. }
        | InboxState::Defaulted { answered_at, .. }
        | InboxState::Dismissed { answered_at } => Some(*answered_at),
    }
}

fn answer_of(state: &InboxState) -> Option<&str> {
    match state {
        InboxState::Answered { answer, .. } => Some(answer.as_str()),
        InboxState::Defaulted { answer, .. } => answer.as_deref(),
        InboxState::Open | InboxState::Dismissed { .. } => None,
    }
}

fn kind_name(kind: InboxKind) -> &'static str {
    match kind {
        InboxKind::Decision => "decision",
        InboxKind::Question => "question",
        InboxKind::Demo => "demo",
        InboxKind::Report => "report",
        InboxKind::Setting => "setting",
    }
}

fn attachment_kind_name(kind: AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Video => "video",
        AttachmentKind::Image => "image",
        AttachmentKind::File => "file",
    }
}

fn source_of(from: &Source) -> String {
    match from {
        Source::Root => "root".to_owned(),
        Source::Session(id) => format!("session {id}"),
        Source::Lane(name) => format!("lane {name}"),
    }
}

/// A unix-millisecond time in the local zone, as `YYYY-MM-DD HH:MM:SS`.
fn local_time(ms: u64) -> String {
    match i64::try_from(ms)
        .ok()
        .and_then(|ms| Local.timestamp_millis_opt(ms).single())
    {
        Some(at) => at.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => format!("{ms} ms"),
    }
}
