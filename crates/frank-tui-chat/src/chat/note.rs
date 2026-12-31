//! Harness messages drawn as tool cards. This file is the only parser of a message's text: it turns the
//! text into the items a card draws. Nothing else reads a note's text back.

use super::model::{CardBody, NoteItem, ToolCard, ToolStatus};

/// The card a harness message draws as: `title` is the card's name, drawn verbatim, and `body` is
/// its one item. Only an advisor note holds several.
pub fn note_card(title: &str, body: &str) -> ToolCard {
    let text = body.trim();
    let item = (!text.is_empty()).then(|| NoteItem {
        label: None,
        action: None,
        text: text.to_owned(),
    });
    items_card(title.to_owned(), item.into_iter().collect())
}

/// The card an advisor note draws as, titled by how many notes it holds.
pub fn advisor_card(body: &str) -> ToolCard {
    let items = parse_items(body);
    let title = match items.len() {
        1 => "Advisor: 1 note".to_owned(),
        count => format!("Advisor: {count} notes"),
    };
    items_card(title, items)
}

/// The card titled `title` whose body is `items`, for a message whose items are already built.
pub fn items_card(title: String, items: Vec<NoteItem>) -> ToolCard {
    ToolCard {
        id: String::new(),
        name: title,
        args: String::new(),
        note: String::new(),
        status: ToolStatus::Ok,
        started: None,
        body: CardBody::Note(items),
    }
}

/// An item while its lines are still gathered.
struct Pending {
    label: Option<String>,
    lines: Vec<String>,
}

/// The items of an advisor note's text. When any line is a `RULE:` or `RULE <n>:` line, those lines start the
/// items and every other line joins the item above it. Otherwise each unindented non-empty line starts
/// an item, and indented lines, fenced code, `<fact ` blocks and `DO NOW` lines join the item above.
fn parse_items(body: &str) -> Vec<NoteItem> {
    let ruled = has_rule_line(body);
    let mut items: Vec<Pending> = Vec::new();
    let mut fence = false;
    let mut fact = false;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if fence {
            fence = !trimmed.starts_with("```");
            join(&mut items, line);
        } else if fact {
            fact = !line.contains("</fact>");
            join(&mut items, line);
        } else if trimmed.starts_with("```") {
            fence = true;
            join(&mut items, line);
        } else if trimmed.starts_with("<fact ") {
            fact = !line.contains("</fact>");
            join(&mut items, line);
        } else if ruled {
            match rule_head(line) {
                Some((label, rest)) => items.push(Pending {
                    label,
                    lines: vec![rest.trim().to_owned()],
                }),
                None => join(&mut items, line),
            }
        } else if trimmed.starts_with("DO NOW")
            || line.starts_with(char::is_whitespace)
            || line.trim().is_empty()
        {
            join(&mut items, line);
        } else {
            items.push(Pending {
                label: None,
                lines: vec![strip_marker(line.trim_end()).to_owned()],
            });
        }
    }
    items.into_iter().filter_map(finish).collect()
}

/// Whether a line outside a fenced code block is a `RULE` line.
fn has_rule_line(body: &str) -> bool {
    let mut fence = false;
    body.lines().any(|line| {
        if line.trim_start().starts_with("```") {
            fence = !fence;
            return false;
        }
        !fence && rule_head(line).is_some()
    })
}

/// Adds `line` to the item above it, or starts an unlabelled item when no item is open.
fn join(items: &mut Vec<Pending>, line: &str) {
    if items.is_empty() {
        items.push(Pending {
            label: None,
            lines: Vec::new(),
        });
    }
    if let Some(item) = items.last_mut() {
        item.lines.push(line.trim_end().to_owned());
    }
}

/// The label and the rest of a `RULE:` or `RULE <n>:` line, after an optional `- ` or `• `. A numbered
/// rule's label is `Rule <n>`. `None` for any other line.
fn rule_head(line: &str) -> Option<(Option<String>, &str)> {
    let line = strip_marker(line.trim());
    let rest = line.strip_prefix("RULE")?;
    if let Some(rest) = rest.strip_prefix(':') {
        return Some((None, rest));
    }
    let rest = rest.strip_prefix(' ')?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (number, rest) = rest.split_at(digits);
    let rest = rest.strip_prefix(':')?;
    (digits > 0).then(|| (Some(format!("Rule {number}")), rest))
}

fn strip_marker(line: &str) -> &str {
    line.strip_prefix("- ")
        .or_else(|| line.strip_prefix("• "))
        .unwrap_or(line)
}

/// The item a gathered set of lines is: the words after its first `DO NOW:`, on a line of its own or
/// inside one, are the action, and every other word is text. `None` for an item with no words at all.
fn finish(pending: Pending) -> Option<NoteItem> {
    let mut action = None;
    let mut text = Vec::new();
    for line in pending.lines {
        match line.split_once("DO NOW:") {
            Some((before, words)) if action.is_none() && !words.trim().is_empty() => {
                action = Some(words.trim().to_owned());
                if !before.trim().is_empty() {
                    text.push(before.trim_end().to_owned());
                }
            }
            _ => text.push(line),
        }
    }
    let text = text.join("\n").trim().to_owned();
    (action.is_some() || pending.label.is_some() || !text.is_empty()).then_some(NoteItem {
        label: pending.label,
        action,
        text,
    })
}
