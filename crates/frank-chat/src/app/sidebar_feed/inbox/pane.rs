//! The Inbox tab's reading pane and row senders, mapped from the feed document's inbox and mail lines.

use std::path::Path;

use frank_sidebar::{InboxPane, PaneOption};
use frank_panel_wire::{InboxFrom, InboxLine, InboxLineState, MailLine};

use super::time::{clock, countdown};

/// The row sender of an item: its lane's label, else the lane or session id, else `root`.
pub fn sender_label(item: &InboxLine) -> String {
    item.from_label
        .clone()
        .or_else(|| item.from_id.clone())
        .unwrap_or_else(|| "root".to_owned())
}

/// The row sender of a mail message: its lane's label, else the sender's hub name, else `mail`.
pub fn mail_sender(mail: &MailLine) -> String {
    mail.from_label
        .clone()
        .or_else(|| mail.from.clone())
        .unwrap_or_else(|| "mail".to_owned())
}

/// The pane of an open item: its options with their notes, the default's position, and the deadline.
pub fn item_pane(item: &InboxLine, now_ms: u64) -> InboxPane {
    let mut meta = base_meta(item);
    if item.decide_by_ms <= now_ms {
        meta.push_str(" · due");
    } else {
        let by = countdown(item.decide_by_ms, now_ms);
        match item.default_option.as_deref() {
            Some(default) => meta.push_str(&format!(" · by {by}, else {default}")),
            None => meta.push_str(&format!(" · by {by}")),
        }
    }
    InboxPane {
        subject: item.title.clone(),
        meta,
        body: reason(item),
        picture: picture_label(item),
        markdown: false,
        options: item
            .options
            .iter()
            .enumerate()
            .map(|(index, label)| PaneOption {
                label: label.clone(),
                note: item.option_notes.get(index).cloned().flatten(),
            })
            .collect(),
        default: item
            .default_option
            .as_ref()
            .and_then(|default| item.options.iter().position(|label| label == default)),
        settled: None,
        thread: Vec::new(),
    }
}

/// The pane of a settled item: its settled line in place of options. An open item has no settled line.
pub fn settled_pane(item: &InboxLine) -> InboxPane {
    let settled = match item.state {
        InboxLineState::Open => None,
        // The answer itself is the thread's last entry, so the settled line does not repeat it.
        InboxLineState::Answered => Some("✓ answered".to_owned()),
        InboxLineState::Defaulted => Some(match item.answer.as_deref() {
            Some(answer) => format!("✓ defaulted to {answer}"),
            // An item that took no default expired with no answer, as an indexed question whose picker was cancelled.
            None => "✓ expired".to_owned(),
        }),
        InboxLineState::Dismissed => Some("✓ dismissed".to_owned()),
    };
    InboxPane {
        subject: item.title.clone(),
        meta: base_meta(item),
        body: reason(item),
        picture: picture_label(item),
        markdown: false,
        options: Vec::new(),
        default: None,
        settled,
        thread: answer_thread(item),
    }
}

/// The reason under the question: the item's body, else its options' descriptions as one plain line.
fn reason(item: &InboxLine) -> String {
    let body = item_body(item);
    if !body.trim().is_empty() {
        return body;
    }
    item.option_notes
        .iter()
        .flatten()
        .map(|note| note.trim())
        .filter(|note| !note.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The picture's caption, or its file name when it has none.
fn picture_label(item: &InboxLine) -> Option<String> {
    let path = item.picture.as_deref()?;
    let caption = item
        .picture_caption
        .as_deref()
        .map(str::trim)
        .filter(|caption| !caption.is_empty());
    Some(match caption {
        Some(caption) => caption.to_owned(),
        None => Path::new(path)
            .file_name()
            .map_or_else(|| path.to_owned(), |name| name.to_string_lossy().into_owned()),
    })
}

/// The body of an item. A lane's report item reads as its unit's story: the outcome line, the missing parts, then a
/// section for each part. A part cut to its excerpt leaves the cut mark at the end, where the pane looks for it.
fn item_body(item: &InboxLine) -> String {
    let Some(unit) = &item.unit else {
        return item.body.clone();
    };
    let mut story = unit.story(&item.body);
    if !story.ends_with('…') && story.lines().any(|line| line.ends_with('…')) {
        story.push_str("\n…");
    }
    story
}

/// The thread of a settled item: its answer as an entry from the operator, dated when it was given.
fn answer_thread(item: &InboxLine) -> Vec<String> {
    match (&item.state, item.answer.as_deref()) {
        (InboxLineState::Answered, Some(answer)) => {
            let when = item.answered_at_ms.map_or_else(String::new, clock);
            std::iter::once(format!("root · {when}")).chain(answer.lines().map(str::to_owned)).collect()
        }
        _ => Vec::new(),
    }
}

/// The pane of a mail message: its first line as the subject, its text as the body, and no options.
pub fn mail_pane(mail: &MailLine, sender: &str) -> InboxPane {
    let meta = match (mail.from_lane, mail.from.as_deref()) {
        (true, Some(from)) => format!("{sender} · lane {from} · mail"),
        _ => format!("{sender} · mail"),
    };
    InboxPane {
        subject: mail.text.lines().next().unwrap_or("").to_owned(),
        meta,
        body: mail.text.clone(),
        picture: None,
        markdown: false,
        options: Vec::new(),
        default: None,
        settled: None,
        thread: Vec::new(),
    }
}

/// The meta line before any deadline: `root · <kind>`, `<sender> · lane <id> · <kind>` or
/// `<sender> · session <id> · <kind>`.
fn base_meta(item: &InboxLine) -> String {
    match item.from_kind {
        InboxFrom::Root => format!("root · {}", item.kind),
        InboxFrom::Lane => format!(
            "{} · lane {} · {}",
            sender_label(item),
            item.from_id.as_deref().unwrap_or(""),
            item.kind
        ),
        InboxFrom::Session => format!(
            "{} · session {} · {}",
            sender_label(item),
            item.from_id.as_deref().unwrap_or(""),
            item.kind
        ),
    }
}

