//! The column's Inbox tab, built from the chat's feed document. The read rule lives in
//! `Sidebar::mark_inbox_read`; this file maps the document and its read flags to the `InboxTab`
//! the column draws.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_sidebar::{InboxFolder, InboxPane, InboxRow, InboxTab, set_inbox_tab};
use frank_rpc::client::UnixClient;
use frank_rpc::commands::inbox::InboxCall;
use frank_panel_wire::{InboxFrom, InboxLine, InboxLineState, InboxView, MailLine, MailView, ReplyLine};
use frank_runtime::runtime::setup::ROOT_ROLE;

use super::super::Ui;

mod pane;
mod time;

/// The verdict word a blocked lane's report opens with.
const BLOCKED: &str = "BLOCKED";

/// What follows the lane count in the one mail that carries the reports of several lanes.
const COMBINED_HEADER: &str = " lanes settled in the same second:";

/// The repeat of an item's body that alone makes a mail its copy; a shorter body must be repeated whole.
const MIN_COPY_BYTES: usize = 16;

/// How much of the outcome line's finding the item's body must hold when the mail repeats less than that.
const FINDING_HEAD_CHARS: usize = 32;

/// Answers open item `item` with `text` and the ticked labels `selected` through the daemon's `Answer` call, the call
/// `frank inbox answer` makes. The docked column's reply, digit and multi-select answers and `frank panel`'s reply box
/// all send here. Says whether the daemon accepted the answer: a refused one leaves the item open.
pub(crate) async fn answer(socket: PathBuf, item: String, text: String, selected: Vec<String>) -> bool {
    let accepted = match UnixClient::connect(&socket).await {
        Ok(mut client) => client
            .inbox(InboxCall::Answer {
                item,
                answer: text,
                selected,
                by: Some("chat".to_owned()),
            })
            .await
            .is_ok(),
        Err(_) => false,
    };
    if !accepted {
        frank_sidebar::inbox_forget_reply_follow();
    }
    accepted
}

/// Reopens answered item `item` through the daemon's `Reopen` call, the undo of `answer`. The docked column's undo
/// key sends here. A refusal (the decision time has passed, or the item is no longer answered) leaves the item as it is.
pub(crate) async fn reopen(socket: PathBuf, item: String) {
    if let Ok(mut client) = UnixClient::connect(&socket).await {
        let _ = client.inbox(InboxCall::Reopen { item }).await;
    }
}

pub(super) fn publish(ui: &Ui<'_>, shown: bool) {
    let mut inbox = ui
        .document
        .as_ref()
        .and_then(|document| document.inbox.clone());
    let mut mail = ui
        .document
        .as_ref()
        .and_then(|document| document.mail.clone());
    ui.state
        .sidebar
        .mark_inbox_read(shown, &mut inbox, &mut mail);
    if shown {
        super::irc::publish_feed(ui);
    }
    publish_document(inbox.as_ref(), mail.as_ref());
}

/// Publishes the Inbox tab from a feed document's inbox and mail. `frank panel` and `frank --tab`
/// have no chat `Ui`, so they publish through this too; their rows are all unread.
pub fn publish_document(inbox: Option<&InboxView>, mail: Option<&MailView>) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    set_inbox_tab(inbox_tab(inbox, mail, now_ms));
}

fn inbox_tab(inbox: Option<&InboxView>, mail: Option<&MailView>, now_ms: u64) -> InboxTab {
    let open: &[InboxLine] = inbox.map_or(&[][..], |view| view.items.as_slice());
    let settled: &[InboxLine] = inbox.map_or(&[][..], |view| view.settled.as_slice());
    let mail_items: &[MailLine] = mail.map_or(&[][..], |view| view.items.as_slice());
    // This is the one place a row gets its folder: an item a person must act on (`InboxLine::person`) is in Needs you;
    // every other open item, and all mail, is in From lanes.
    let mut posted: Vec<(&InboxLine, InboxRow)> = open.iter().map(|item| (item, needs_row(item, now_ms))).collect();
    // Done keeps the answers within the panel bound; an older one is still in the records. An answer past the
    // bound shows nowhere, so its mail is not hidden behind it either.
    let settled_shown: Vec<&InboxLine> = settled
        .iter()
        .filter(|item| item.answered_at_ms.is_some_and(|at| now_ms.saturating_sub(at) < frank_panel_wire::SETTLED_LIST_MS))
        .collect();
    let mut reports: Vec<InboxRow> = Vec::new();
    for mail in mail_items {
        if let Some((_, row)) = posted.iter_mut().find(|(item, _)| is_mail_of(mail, item)) {
            // The item's row stands for both, and keeps the mail's reply box.
            row.reply = true;
            row.folded.push(mail.id.clone());
        } else if !is_lane_report(mail) || !settled_shown.iter().any(|item| item.state != InboxLineState::Defaulted && is_mail_of(mail, item)) {
            // An item that only expired was acted on by nobody, so its mail is not hidden.
            reports.push(mail_row(mail));
        }
    }
    let mut needs: Vec<(u64, InboxRow)> = Vec::new();
    let mut lanes: Vec<InboxRow> = Vec::new();
    for (item, row) in posted {
        if item.person {
            needs.push((item.created_ms, row));
        } else {
            lanes.push(row);
        }
    }
    lanes.append(&mut reports);
    // Newest first; the stable sort keeps the feed's order for equal timestamps.
    needs.sort_by(|a, b| b.0.cmp(&a.0));
    let needs: Vec<InboxRow> = needs.into_iter().map(|(_, row)| row).collect();
    let done: Vec<InboxRow> = settled_shown.iter().map(|item| done_row(item)).collect();
    let reply_lines: &[ReplyLine] = inbox.map_or(&[][..], |view| view.replies.as_slice());
    let replies: Vec<InboxRow> = reply_lines.iter().map(reply_row).collect();
    InboxTab {
        folders: [folder(&needs), folder(&lanes), folder(&done), folder(&replies)],
        rows: [needs, lanes, done, replies],
        // Every mail is a row of its own, folded into an item's row, or left out because an item tells it.
        placed: mail_items
            .iter()
            .map(|mail| mail.id.clone())
            .chain(inbox.into_iter().flat_map(|view| view.told_mail.iter().cloned()))
            .collect(),
    }
}

/// A lane's settle report as mail: it opens with its verdict word, or is the one mail that carries the
/// reports of several lanes that settled in the same second. A `READY` or `ROUTINE` text that asks a
/// question is a lane's message unless it has the settle mail's form.
fn is_lane_report(mail: &MailLine) -> bool {
    mail.from_lane
        && (mail.text.starts_with(BLOCKED)
            || ["READY", "ROUTINE"].iter().any(|word| {
                mail.text
                    .strip_prefix(word)
                    .is_some_and(|rest| !rest.contains('?') || is_settle_form(rest, word))
            })
            || is_combined_mail(&mail.text))
}

/// Whether `rest`, what follows a mail's verdict `word`, is a settle mail's: the daemon puts an outcome line,
/// `<word> [sha] | <finding>`, before the report, and `<word> [sha]` when the report is one line.
fn is_settle_form(rest: &str, word: &str) -> bool {
    let rest = rest.trim_start();
    let (token, after) = rest.split_once(' ').unwrap_or((rest, ""));
    let sha = token.len() >= 7 && token.bytes().all(|byte| byte.is_ascii_hexdigit());
    let rest = if sha { after } else { rest };
    rest.starts_with("| ") || rest.starts_with(word)
}

/// Whether `text` is the one mail of several lanes: a lane count, then `COMBINED_HEADER`.
fn is_combined_mail(text: &str) -> bool {
    text.split_once(COMBINED_HEADER)
        .is_some_and(|(count, _)| !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Whether `mail` is the mail copy of report item `item`. A BLOCKED lane's report reaches the root twice:
/// as an item, and as mail that puts a one-line outcome before the same report. Both texts are cut excerpts,
/// so the report inside the mail is a prefix of the item's body. Another report of the same lane is not.
/// A long outcome line leaves only a few characters of the report; its finding then tells the reports apart.
/// Only a mail that opens with `BLOCKED` is a copy: a combined mail or a later report may quote the old one.
fn is_mail_of(mail: &MailLine, item: &InboxLine) -> bool {
    if item.kind != "report"
        || item.from_kind != InboxFrom::Lane
        || mail.from != item.from_id
        || !mail.text.starts_with(BLOCKED)
    {
        return false;
    }
    let body = item.body.trim_end_matches('…');
    // The mail's copy is compared from the report's verdict, which may follow a `Playbook:` line.
    let body = match body.find(BLOCKED) {
        Some(at) if body.starts_with("Playbook:") => &body[at..],
        _ => body,
    };
    mail.text.match_indices(BLOCKED).skip(1).any(|(at, _)| {
        let report = mail.text[at..].trim_end_matches('…');
        body.starts_with(report)
            && (report.len() >= body.len().min(MIN_COPY_BYTES) || holds_finding(body, &mail.text[..at]))
    })
}

/// Whether `body` holds the start of the finding that `outcome`, a mail's `BLOCKED | finding` line, names.
fn holds_finding(body: &str, outcome: &str) -> bool {
    let Some((_, finding)) = outcome.split_once(" | ") else {
        return false;
    };
    let finding = finding.trim_end();
    let head = finding.char_indices().nth(FINDING_HEAD_CHARS).map_or(finding, |(at, _)| &finding[..at]);
    !head.is_empty() && body.contains(head)
}

fn folder(rows: &[InboxRow]) -> InboxFolder {
    InboxFolder {
        count: rows.len(),
        unread: rows.iter().filter(|row| row.unread).count(),
    }
}

/// An item's row text, and whether its unit has a failed part, which draws the row in the failure colour as an
/// urgent one. The failing and missing parts come before the title: a narrow column cuts the end of the text, and the
/// unit's name has the sender column to itself.
fn row_subject(item: &InboxLine) -> (String, bool) {
    match item.unit.as_ref().and_then(|unit| unit.trouble()) {
        Some(trouble) => (format!("{} · {}", trouble.text, item.title), trouble.failed),
        None => (item.title.clone(), false),
    }
}

/// An open item: unread until the Inbox tab has shown it and then been left.
fn needs_row(item: &InboxLine, now_ms: u64) -> InboxRow {
    let (subject, failed) = row_subject(item);
    InboxRow {
        unread: unread(item.read),
        urgent: item.urgent || failed,
        glyph: kind_glyph(&item.kind),
        sender: pane::sender_label(item),
        subject,
        time: time::countdown(item.decide_by_ms, now_ms),
        time_hot: time::time_hot(item.decide_by_ms, now_ms),
        lane: lane_of(item),
        item: Some(item.id.clone()),
        entry: None,
        reply: false,
        free_text: item.kind == "question",
        multi: item.multi,
        mail: None,
        folded: Vec::new(),
        pane: pane::item_pane(item, now_ms),
    }
}

fn mail_row(mail: &MailLine) -> InboxRow {
    let sender = pane::mail_sender(mail);
    let lane = mail.from.clone().filter(|_| mail.from_lane);
    let pane = pane::mail_pane(mail, &sender);
    InboxRow {
        unread: unread(mail.read),
        urgent: false,
        glyph: '✉',
        sender,
        subject: mail.text.lines().next().unwrap_or_default().to_owned(),
        time: time::clock(mail.time_ms),
        time_hot: false,
        reply: lane.is_some(),
        lane,
        item: None,
        entry: None,
        free_text: false,
        multi: false,
        pane,
        mail: Some(mail.id.clone()),
        folded: Vec::new(),
    }
}

/// A root-chat reply. It is read on arrival, so it is never unread. Its subject is its first
/// non-blank line; its pane shows the whole text as markdown.
fn reply_row(reply: &ReplyLine) -> InboxRow {
    let subject = reply
        .text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned();
    let when = time::clock_secs(reply.time_ms);
    InboxRow {
        glyph: '›',
        sender: ROOT_ROLE.to_owned(),
        subject: subject.clone(),
        time: when.clone(),
        entry: Some(reply.entry_id.clone()),
        pane: InboxPane {
            subject,
            meta: format!("{ROOT_ROLE} · {when}"),
            body: reply.text.clone(),
            markdown: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A settled item. Settled rows never get a read flag, so they are never unread.
fn done_row(item: &InboxLine) -> InboxRow {
    let (subject, failed) = row_subject(item);
    InboxRow {
        urgent: failed,
        glyph: if item.state == InboxLineState::Defaulted {
            '○'
        } else {
            '✓'
        },
        sender: pane::sender_label(item),
        subject,
        time: item.answered_at_ms.map_or_else(String::new, time::clock),
        lane: lane_of(item),
        pane: pane::settled_pane(item),
        item: Some(item.id.clone()),
        entry: None,
        ..Default::default()
    }
}

/// An item or mail row is unread until the Inbox tab has shown it and then been left.
fn unread(read: Option<bool>) -> bool {
    read != Some(true)
}

/// The posting lane's id, when the item came from a lane: the row opens that lane.
fn lane_of(item: &InboxLine) -> Option<String> {
    item.from_id
        .clone()
        .filter(|_| item.from_kind == InboxFrom::Lane)
}

/// The kind mark of an open item: a question draws `?` and a decision `!`; the other kinds keep
/// their glyphs (`setting` ⚙, `demo` ▶, `report` ≡), and any kind the feed adds draws ◆.
fn kind_glyph(kind: &str) -> char {
    match kind {
        "question" => '?',
        "decision" => '!',
        "setting" => '⚙',
        "demo" => '▶',
        "report" => '≡',
        _ => '◆',
    }
}

