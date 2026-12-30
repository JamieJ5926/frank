//! The approval row: the prompt above the input box while a gated tool call waits for a verdict.
//! A title line, the call's arguments one line each, and a key hint line. The text, colours and
//! row limit come from `Look`; the key labels come from the caller's key table.

use std::borrow::Cow;

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use crate::chat::Look;
use frank_fmt::text::fill;
use frank_tui::utils::{
    normalize_terminal_output, truncate_middle_plain, visible_width, wrap_text_with_ansi,
};

/// Columns of indent before an argument row.
const BODY_INDENT: &str = "  ";

/// What stands in the middle of a line cut to fit its width.
const CUT: &str = "…";

/// What stands for an unbound key in text that cannot be left out.
const UNBOUND: &str = "unbound";

/// `template` with every hint for an unbound key left out, ready to fill. `keys` pairs a
/// placeholder's name with its key label; `""` means unbound.
///
/// The template is read as parts, each ending at ` • `, ` · `, `, `, two spaces or a full stop
/// before a space, outside round brackets. A part holding an unbound placeholder loses the
/// innermost round bracket around it; with no such bracket, or with nothing left, the whole part
/// goes with its separator. A bracket or part that also holds another placeholder, a bound key or
/// a value such as `{seconds}`, stays, with the unbound key written as `unbound`. With every
/// named key bound the template comes back unchanged.
pub fn drop_unbound<'a>(template: &'a str, keys: &[(&str, &str)]) -> Cow<'a, str> {
    let unbound: Vec<String> = keys
        .iter()
        .filter(|(_, label)| label.is_empty())
        .map(|(name, _)| format!("{{{name}}}"))
        .collect();
    if !unbound.iter().any(|mark| template.contains(mark.as_str())) {
        return Cow::Borrowed(template);
    }
    let mut out = String::with_capacity(template.len());
    let mut separator = "";
    let mut rest = template;
    loop {
        let (part, next_separator, tail) = split_part(rest);
        if let Some(kept) = keep_part(part, &unbound) {
            if !out.is_empty() {
                out.push_str(separator);
            }
            out.push_str(&kept);
        }
        if next_separator.is_empty() {
            return Cow::Owned(out);
        }
        separator = next_separator;
        rest = tail;
    }
}

/// The first part of `text`, the separator that ends it and what follows. The separator is `""`
/// for the last part.
fn split_part(text: &str) -> (&str, &str, &str) {
    let mut depth = 0usize;
    for (at, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth > 0 {
            continue;
        }
        let tail = &text[at..];
        let length = [" • ", " · ", "  ", ", "]
            .iter()
            .find(|separator| tail.starts_with(*separator))
            .map(|separator| separator.len())
            .or_else(|| (tail.starts_with(' ') && text[..at].ends_with('.')).then_some(1));
        if let Some(length) = length {
            return (&text[..at], &tail[..length], &tail[length..]);
        }
    }
    (text, "", "")
}

/// `part` with each unbound placeholder dealt with: its round bracket removed, or `unbound` written
/// in its place. `None` when the part goes whole.
fn keep_part<'a>(part: &'a str, unbound: &[String]) -> Option<Cow<'a, str>> {
    let mut kept = Cow::Borrowed(part);
    while let Some((at, mark)) = unbound
        .iter()
        .filter_map(|mark| kept.find(mark.as_str()).map(|at| (at, mark)))
        .min_by_key(|(at, _)| *at)
    {
        let bracket = round_bracket(&kept, at);
        let around = bracket.map_or(&kept[..], |(open, close)| &kept[open..=close]);
        if names_other(around, unbound) {
            kept.to_mut().replace_range(at..at + mark.len(), UNBOUND);
            continue;
        }
        let (open, close) = bracket?;
        let joined = format!("{}{}", kept[..open].trim_end(), &kept[close + 1..]);
        let trimmed = joined.trim();
        if trimmed.is_empty() {
            return None;
        }
        kept = Cow::Owned(trimmed.to_owned());
    }
    Some(kept)
}

/// Where the innermost round bracket around byte `at` of `text` opens and closes.
fn round_bracket(text: &str, at: usize) -> Option<(usize, usize)> {
    let mut opened = Vec::new();
    for (index, c) in text[..at].char_indices() {
        match c {
            '(' => opened.push(index),
            ')' => {
                opened.pop();
            }
            _ => {}
        }
    }
    let open = opened.pop()?;
    let mut depth = 0usize;
    let close = text[at..].char_indices().find_map(|(index, c)| match c {
        '(' => {
            depth += 1;
            None
        }
        ')' if depth == 0 => Some(at + index),
        ')' => {
            depth -= 1;
            None
        }
        _ => None,
    })?;
    Some((open, close))
}

/// Whether `text` holds a placeholder that is not an unbound key's.
fn names_other(text: &str, unbound: &[String]) -> bool {
    text.match_indices('{').any(|(at, _)| {
        let tail = &text[at..];
        !unbound.iter().any(|mark| tail.starts_with(mark.as_str()))
            && tail[1..].split_once('}').is_some_and(|(name, _)| {
                !name.is_empty() && name.chars().all(char::is_alphanumeric)
            })
    })
}

/// One held call and the keys that answer it.
#[derive(Debug, Clone, Copy)]
pub struct ApprovalRow<'a> {
    pub number: usize,
    /// How many more calls wait behind this one.
    pub queued: usize,
    /// The helper that asked for the call; `None` when this chat asked.
    pub requester: Option<&'a str>,
    pub tool_name: &'a str,
    /// The call's arguments as logical lines, not yet wrapped.
    pub body: &'a [String],
    /// The input box holds a draft, so a printable key types instead of answering.
    pub draft: bool,
    pub approve_key: &'a str,
    pub deny_key: &'a str,
    pub interrupt_key: &'a str,
    /// The person opened the card to its full height with the expand key, so the card takes the
    /// status and pending rows too.
    pub expanded: bool,
}

impl ApprovalRow<'_> {
    /// The row's lines at `width` columns and at most `max_rows` rows: the title on one line with
    /// the asker and the queue count, the arguments, and the key hint on one line. An argument
    /// longer than the width wraps at word boundaries onto further rows. The gate's reason, the
    /// last argument, takes its rows first and shows whole while the window has room for it; the
    /// rows before it are cut to the room left. The omitted count rides on the hint line only when
    /// it fits beside the whole hint; the hint is never cut while it fits `width`. The title is cut
    /// in its middle to `width`.
    /// Below two rows only the title is drawn.
    pub fn lines(&self, width: usize, max_rows: usize, look: &Look) -> Vec<Line<'static>> {
        if max_rows == 0 {
            return Vec::new();
        }
        let width = width.max(1);
        let fg = |colour: u8| Style::default().fg(Color::Indexed(colour));
        let queued = if self.queued == 0 {
            String::new()
        } else {
            fill(
                &look.theme.approval_queued,
                &[("count", &self.queued.to_string())],
            )
        };
        let asker = self.requester.map_or_else(
            || "this chat".to_owned(),
            |requester| format!("helper {requester}"),
        );
        let title = fill(
            &look.theme.approval_title,
            &[
                ("number", &self.number.to_string()),
                ("tool", self.tool_name),
                ("asker", &asker),
                ("queued", &queued),
            ],
        );
        let mut lines = vec![Line::styled(
            truncate_middle_plain(&title, width, CUT),
            fg(look.theme.approval_title_colour),
        )];
        if max_rows < 2 {
            return lines;
        }

        let body_width = width.saturating_sub(BODY_INDENT.len()).max(1);
        // Each argument as its rows, wrapped at word boundaries. Blank arguments after the last
        // one with text, such as a command's trailing newlines, draw no row.
        let body_end = self
            .body
            .iter()
            .rposition(|line| !line.trim().is_empty())
            .map_or(0, |at| at + 1);
        let groups: Vec<Vec<String>> = self.body[..body_end]
            .iter()
            .map(|line| {
                show_controls(line)
                    .split('\n')
                    .flat_map(|row| wrap_text_with_ansi(row, body_width))
                    .map(|part| format!("{BODY_INDENT}{part}"))
                    .collect()
            })
            .collect();
        // The title and the hint take two rows of the budget; the arguments get the rest, up to the
        // theme's limit. Expanded, the card takes what the pane gives, so the theme's limit lifts.
        let body_cap = if self.expanded {
            usize::MAX
        } else {
            look.theme.approval_max_rows
        };
        let body_budget = body_cap.min(max_rows.saturating_sub(2));
        let body_style = fg(look.theme.body);
        let total: usize = groups.iter().map(Vec::len).sum();
        let more_text = |template: &str, count: usize| {
            fill(
                template,
                &[
                    ("count", &count.to_string()),
                    ("expand", &look.expand_key_label),
                ],
            )
        };
        // The last argument is the gate's reason. Its rows take the budget first, so a long command
        // never pushes the reason off the card; the rows before it keep the first of what is left,
        // and the count of rows left out rides on the hint line rather than taking a body slot.
        let (front, reason): (Vec<String>, Vec<String>) = match groups.split_last() {
            Some((last, rest)) => (rest.concat(), last.clone()),
            None => (Vec::new(), Vec::new()),
        };
        let reason_shown = reason.len().min(body_budget);
        let front_shown = front.len().min(body_budget - reason_shown);
        let omitted = total - front_shown - reason_shown;
        lines.extend(
            front
                .into_iter()
                .take(front_shown)
                .chain(reason.into_iter().take(reason_shown))
                .map(|row| Line::styled(row, body_style)),
        );

        let template = if self.draft {
            &look.theme.approval_draft_hint
        } else {
            &look.theme.approval_hint
        };
        let keys = [
            ("approve", self.approve_key),
            ("deny", self.deny_key),
            ("interrupt", self.interrupt_key),
        ];
        let hint = fill(&drop_unbound(template, &keys), &keys);
        // The count is dropped rather than cut into the hint, so every key label stays in view.
        // The count with the expand key when it fits beside the hint, else the shorter count.
        let more = (omitted > 0)
            .then(|| {
                [&look.theme.approval_more_key, &look.theme.approval_more]
                    .into_iter()
                    .map(|template| format!("  {}", more_text(template, omitted)))
                    .find(|more| visible_width(&hint) + visible_width(more) <= width)
            })
            .flatten();
        match more {
            Some(more) => lines.push(Line::from(vec![
                Span::styled(hint, fg(look.theme.approval_key_colour)),
                Span::styled(more, fg(look.theme.tool_more)),
            ])),
            None => lines.push(Line::styled(
                truncate_middle_plain(&hint, width, CUT),
                fg(look.theme.approval_key_colour),
            )),
        }
        lines
    }
}

/// The text with each control character drawn as printable text, so no escape sequence survives.
/// The approval row must show every printable character of the call, but `wrap_text_with_ansi`
/// counts an escape-shaped span as zero columns while the terminal hides its ESC and BEL, which
/// cut the payload at the pane edge. An ASCII control character becomes caret text (`^[` for ESC,
/// `^G` for BEL), any other control character becomes `\u{hex}`, and a line break stays for the
/// wrap to split on.
pub(crate) fn show_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in normalize_terminal_output(text).chars() {
        match c {
            '\n' => out.push(c),
            c if c.is_ascii_control() => {
                out.push('^');
                out.push((c as u8 ^ 0x40) as char);
            }
            c if c.is_control() => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}
