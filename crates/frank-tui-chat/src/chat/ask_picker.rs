//! The ask picker: the question and numbered options the `ask` tool opens above the input box, or
//! the answer editor in place of the options. Ported from a reference terminal UI's question
//! extension at a pinned revision, without its rule lines.
//! Rows are ratatui lines coloured from `Look`.

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use super::look::Look;
use super::model::AskView;
use super::select_list::cut;
use frank_tui::utils::{strip_terminal_sequences, visible_width, wrap_text_with_ansi};

/// The progress mark and the ticked-count prefix that lead an open ask's question, as `(progress, count_prefix)`. Each
/// is empty when it does not show. The rows path and the native question card (`tsp_parts::ask_nodes`) both draw them.
pub fn question_leads(view: &AskView<'_>, look: &Look) -> (String, String) {
    let progress = view.progress.map_or(String::new(), |(index, total)| {
        look.theme
            .ask_progress
            .replace("{index}", &index.to_string())
            .replace("{total}", &total.to_string())
    });
    let ticked = view
        .checked
        .as_deref()
        .map_or(0, |checked| checked.iter().filter(|&&on| on).count());
    let count_prefix = if ticked > 0 {
        look.theme
            .ask_selected
            .replace("{count}", &ticked.to_string())
    } else {
        String::new()
    };
    (progress, count_prefix)
}

/// Read-only overview lines, shared with the native question card.
pub(super) fn batch_summary<'a>(
    view: &'a AskView<'_>,
    look: &'a Look,
) -> impl Iterator<Item = String> + 'a {
    let heading = (!view.batch.is_empty()).then(|| "Questions in this batch".to_owned());
    let summaries = view.batch.iter().enumerate().map(move |(index, item)| {
        let question = strip_terminal_sequences(&one_line(item.question));
        let mut line = format!("{}. {question}", index + 1);
        if let Some(label) = item.recommendation {
            let label = strip_terminal_sequences(&one_line(label));
            line.push_str(" — ");
            line.push_str(&label);
            if !label.ends_with(&look.theme.ask_recommended) {
                line.push_str(&look.theme.ask_recommended);
            }
        }
        line
    });
    heading.into_iter().chain(summaries)
}

/// The picker's rows and, while the answer editor is open, the editor cursor as (row, column)
/// within `lines`.
pub struct Picker {
    pub lines: Vec<Line<'static>>,
    pub cursor: Option<(usize, usize)>,
    /// Whether the first `PREVIEW_ROWS` rows are the preview card, bordered with the card's inner rect inside.
    pub preview_card: bool,
}

/// The preview card's rows, borders included. A card is drawn only when the picker has these rows and two more, for
/// the cursor option and the help row.
/// Look-changing floor: moving it changes the picker card. Not config unless the user asks.
pub const PREVIEW_ROWS: u16 = 6;

/// The picker at `width` columns, at most `max_rows` rows tall: the question, the options around
/// the cursor, then the help row. The question wraps and each option label takes one row, cut
/// with the look's ellipsis. The question gives way first: when it or the editor is too tall, its
/// leading rows are kept, and the cursor option or editor cursor row and the help row stay inside
/// `max_rows`. It gives way until every option shows; when they cannot all show beside it, it keeps
/// up to half the rows, plus any the whole options leave unused, and a `(n/total)` row, from
/// three rows up, counts the options. At one row only the cursor row is kept.
///
/// A preview with no room for its card names the preset under the question. When the question has one row
/// the name follows it in brackets, if that leaves the text whole or half the row. With no question row
/// there is no name.
pub fn lines(view: &AskView<'_>, width: u16, max_rows: u16, look: &Look) -> Picker {
    if let Some(preset) = view.preview
        && max_rows >= PREVIEW_ROWS + 2
    {
        let rest = rows(view, width, max_rows - PREVIEW_ROWS, None, look);
        let mut lines = preview_card(view.question, preset, usize::from(width), look);
        lines.extend(rest.lines);
        return Picker {
            lines,
            cursor: rest
                .cursor
                .map(|(row, col)| (row + usize::from(PREVIEW_ROWS), col)),
            preview_card: true,
        };
    }
    let name = view.preview.map(preset_name);
    rows(view, width, max_rows, name.as_deref(), look)
}

/// The picker's rows under the preview card, or all of them when no card is drawn. `name` is the
/// preset to name beside the question, set when a preview's card was dropped.
fn rows(view: &AskView<'_>, width: u16, max_rows: u16, name: Option<&str>, look: &Look) -> Picker {
    let width = usize::from(width);
    // Every row above the help row, which is always the last row.
    let room = usize::from(max_rows).saturating_sub(1);
    let question_style = Style::default().add_modifier(look.bold_style);
    let muted = Style::default().fg(Color::Indexed(look.theme.select_description));
    let (progress, count_prefix) = question_leads(view, look);
    let lead = if progress.is_empty() {
        String::new()
    } else {
        format!("{progress} ")
    };
    let mut question = wrapped(
        &format!("{lead}{count_prefix}{}", one_line(view.question)),
        "",
        "",
        width,
        question_style,
    );
    if let Some(first) = question.first_mut() {
        *first = split_progress(first, progress.chars().count(), muted);
    }
    // The rows the question asks for: the preset's name takes one of its own.
    let wanted = question.len() + usize::from(name.is_some());

    if let Some((editor_lines, (row, col))) = view.editor {
        // The label and the editor rows around the cursor outrank the question.
        let label_rows = usize::from(room >= 2);
        let question_rows = wanted.min(room.saturating_sub(1 + label_rows));
        let budget = room.saturating_sub(question_rows + label_rows);
        let heights = vec![1; editor_lines.len()];
        let (first, end) = window(&heights, row, budget);
        let mut lines = question_block(question, name, question_rows, width, look);
        if label_rows == 1 {
            lines.push(Line::raw(cut(
                &look.theme.ask_editor_label,
                width,
                &look.theme.select_ellipsis,
            )));
        }
        let mut cursor = None;
        for (index, text) in editor_lines
            .iter()
            .enumerate()
            .skip(first)
            .take(end - first)
        {
            let at = (index == row).then_some(col);
            let (line, at_col) = editor_row(text, at, index == 0, width, look);
            if at.is_some() {
                cursor = Some((lines.len(), at_col));
            }
            lines.push(line);
        }
        lines.push(help_row(&look.ask_editor_help, width, look));
        lines.truncate(usize::from(max_rows));
        return Picker {
            lines,
            cursor,
            preview_card: false,
        };
    }

    let blank = " ".repeat(visible_width(&look.theme.ask_cursor));
    let selected_style = Style::default().fg(Color::Indexed(look.theme.select_selected));
    let done: Option<(&str, Option<&str>)> = view
        .checked
        .is_some()
        .then_some((look.theme.ask_done.as_str(), None));
    let mut groups: Vec<Vec<Line<'static>>> = view
        .options
        .iter()
        .map(|(label, description)| (label.as_str(), *description))
        .chain(done)
        .enumerate()
        .map(|(index, (label, description))| {
            let selected = index == view.cursor;
            let marker = if selected {
                look.theme.ask_cursor.as_str()
            } else {
                blank.as_str()
            };
            let boxed = view
                .checked
                .as_deref()
                .and_then(|checked| checked.get(index))
                .map_or(String::new(), |&on| {
                    let glyph = if on {
                        &look.theme.ask_checked
                    } else {
                        &look.theme.ask_unchecked
                    };
                    format!("{glyph} ")
                });
            let number = format!("{}. {boxed}", index + 1);
            let indent = " ".repeat(visible_width(&blank) + visible_width(&number));
            let label_style = if selected {
                selected_style
            } else {
                Style::default()
            };
            let suffix = if view.recommended == Some(index)
                && !one_line(label).ends_with(&look.theme.ask_recommended)
            {
                look.theme.ask_recommended.as_str()
            } else {
                ""
            };
            let room_for_label = width
                .saturating_sub(visible_width(&indent) + visible_width(suffix))
                .max(1);
            let label = cut(
                &strip_terminal_sequences(&one_line(label)),
                room_for_label,
                &look.theme.select_ellipsis,
            );
            let mut rows = vec![Line::styled(
                format!("{marker}{number}{label}{suffix}"),
                label_style,
            )];
            if let Some(description) = description.map(one_line).filter(|text| !text.is_empty()) {
                rows.extend(wrapped(&description, &indent, &indent, width, muted));
            }
            rows
        })
        .collect();
    let cursor = view.cursor.min(groups.len().saturating_sub(1));
    // The cursor option keeps its leading rows, at least one, within the room above help.
    let mut keep = groups
        .get(cursor)
        .map_or(0, |group| group.len().min(room).max(1));
    let options = groups.len();
    let height: usize = groups
        .iter()
        .enumerate()
        .map(|(index, group)| if index == cursor { keep } else { group.len() })
        .sum();
    // The options take the rows they need and the question gives way. When they cannot all show
    // beside it, the question still keeps up to half the room.
    let share = if height < room {
        room - height
    } else {
        room / 2
    };
    let question_share = wanted.min(share);
    // Options left out are counted on a row of their own, as `SelectList` counts them.
    let hidden =
        options > 1 && height > room.saturating_sub(question_share.min(room.saturating_sub(keep)));
    let counter = usize::from(hidden && room >= 3);
    if counter == 1 {
        // A long description gives up rows before the question loses its last one.
        keep = keep.min(room - 2);
    }
    if let Some(group) = groups.get_mut(cursor) {
        group.truncate(keep);
    }
    let question_floor = question_share.min(room.saturating_sub(keep + counter));
    let heights: Vec<usize> = groups.iter().map(Vec::len).collect();
    let budget = room.saturating_sub(question_floor + counter);
    let (first, end) = window(&heights, cursor, budget);
    // Rows the window cannot fill with a whole option go back to the question.
    let used: usize = heights[first..end].iter().sum();
    let question_rows = wanted.min(room.saturating_sub(used + counter));
    let mut lines = question_block(question, name, question_rows, width, look);
    for (index, group) in groups.into_iter().enumerate() {
        if (first..end).contains(&index) {
            lines.extend(group);
        }
    }
    if counter == 1 {
        let scroll = look
            .theme
            .select_scroll_format
            .replace("{selected}", &(cursor + 1).to_string())
            .replace("{total}", &options.to_string());
        lines.push(Line::styled(
            cut(
                &scroll,
                width.saturating_sub(2),
                &look.theme.select_ellipsis,
            ),
            muted,
        ));
    }
    let help = match (view.preview.is_some(), view.stops_reply, view.draft) {
        (true, true, false) => &look.ask_preview_help_twice,
        (true, false, false) => &look.ask_preview_help,
        (true, true, true) => &look.ask_preview_draft_help_twice,
        (true, false, true) => &look.ask_preview_draft_help,
        (false, true, _) => &look.theme.ask_help_twice,
        (false, false, _) => &look.ask_help,
    };
    lines.push(help_row(help, width, look));
    if !view.batch.is_empty() {
        // Never trade a focused question, option or hint for the overview. Show it whole or not at all.
        let spare = usize::from(max_rows).saturating_sub(lines.len());
        if spare > view.batch.len() {
            let overview: Vec<_> = batch_summary(view, look)
                .flat_map(|text| wrapped(&text, "", "", width, muted))
                .take(spare + 1)
                .collect();
            if overview.len() <= spare {
                lines.splice(..0, overview);
            }
        }
    }
    lines.truncate(usize::from(max_rows));
    Picker {
        lines,
        cursor: None,
        preview_card: false,
    }
}

/// The preview card, `PREVIEW_ROWS` rows tall: a box in the look's frame glyphs, its body the
/// question and the preset's name. The rows inside the border are the rect the card loop paints.
fn preview_card(question: &str, preset: &str, width: usize, look: &Look) -> Vec<Line<'static>> {
    let style = Style::default().fg(Color::Indexed(look.theme.tool_pending));
    let side = visible_width(&look.theme.frame_vertical);
    let inner = width.saturating_sub(2 * side + 2);
    let rule = |columns: usize| {
        let glyph = &look.theme.frame_horizontal;
        let glyph_w = visible_width(glyph).max(1);
        format!(
            "{}{}",
            glyph.repeat(columns / glyph_w),
            " ".repeat(columns % glyph_w)
        )
    };
    let top = format!(
        "{}{}{}",
        look.theme.frame_top_left,
        rule(width.saturating_sub(
            visible_width(&look.theme.frame_top_left) + visible_width(&look.theme.frame_top_right)
        )),
        look.theme.frame_top_right
    );
    let bottom = format!(
        "{}{}{}",
        look.theme.frame_bottom_left,
        rule(width.saturating_sub(
            visible_width(&look.theme.frame_bottom_left)
                + visible_width(&look.theme.frame_bottom_right)
        )),
        look.theme.frame_bottom_right
    );
    let body = [
        one_line(question),
        preset_name(preset),
        String::new(),
        String::new(),
    ];
    let mut lines = vec![Line::styled(top, style)];
    for text in body {
        let text = cut(
            &strip_terminal_sequences(&text),
            inner,
            &look.theme.select_ellipsis,
        );
        let pad = " ".repeat(inner.saturating_sub(visible_width(&text)));
        lines.push(Line::styled(
            format!("{v} {text}{pad} {v}", v = look.theme.frame_vertical),
            style,
        ));
    }
    lines.push(Line::styled(bottom, style));
    lines
}

/// How a preview's preset is named, on the card and beside the question when the card is dropped.
fn preset_name(preset: &str) -> String {
    format!("preset {preset}")
}

/// The question's first `count` rows. A `name` keeps the last of them for itself, so it is not cut
/// with a long question. With one row the question's text comes first: the name follows it in brackets when
/// both fit whole or the name takes at most half the row, the text cut to leave it room, and is dropped
/// otherwise.
fn question_block(
    mut question: Vec<Line<'static>>,
    name: Option<&str>,
    count: usize,
    width: usize,
    look: &Look,
) -> Vec<Line<'static>> {
    let Some(name) = name else {
        question.truncate(count);
        return question;
    };
    let muted = Style::default().fg(Color::Indexed(look.theme.select_description));
    let ellipsis = &look.theme.select_ellipsis;
    // A question that wrapped does not fit one row, however short its first row is.
    let one_row = question.len() == 1;
    if count == 1
        && let Some(first) = question.first_mut()
    {
        let suffix = format!(" ({name})");
        let suffix_width = visible_width(&suffix);
        let text_width: usize = first
            .spans
            .iter()
            .map(|span| visible_width(&span.content))
            .sum();
        if suffix_width <= width / 2 || (one_row && text_width + suffix_width <= width) {
            let mut left = width.saturating_sub(suffix_width);
            for span in &mut first.spans {
                let text = cut(&span.content, left, ellipsis);
                left = left.saturating_sub(visible_width(&text));
                span.content = text.into();
            }
            first.spans.push(Span::styled(suffix, muted));
        }
        question.truncate(1);
    } else {
        question.truncate(count.saturating_sub(1));
        if count > 0 {
            question.push(Line::styled(cut(name, width, ellipsis), muted));
        }
    }
    question
}

/// `line` with its first `lead_chars` chars in `lead_style`: the progress mark leads the question
/// but is not question text.
fn split_progress(line: &Line<'static>, lead_chars: usize, lead_style: Style) -> Line<'static> {
    let Some(span) = line.spans.first() else {
        return line.clone();
    };
    if lead_chars == 0 || span.content.chars().count() < lead_chars {
        return line.clone();
    }
    let split = span
        .content
        .char_indices()
        .nth(lead_chars)
        .map_or(span.content.len(), |(at, _)| at);
    Line::from(vec![
        Span::styled(span.content[..split].to_owned(), lead_style),
        Span::styled(span.content[split..].to_owned(), span.style),
    ])
}

/// The option range `[first, end)` holding the cursor's option and the neighbours that fit in
/// `budget` rows. The window grows downward first, then upward.
fn window(heights: &[usize], cursor: usize, budget: usize) -> (usize, usize) {
    if heights.is_empty() {
        return (0, 0);
    }
    let cursor = cursor.min(heights.len() - 1);
    let (mut first, mut end) = (cursor, cursor + 1);
    let mut used = heights[cursor];
    loop {
        if end < heights.len() && used + heights[end] <= budget {
            used += heights[end];
            end += 1;
        } else if first > 0 && used + heights[first - 1] <= budget {
            first -= 1;
            used += heights[first];
        } else {
            return (first, end);
        }
    }
}

/// `text` wrapped to `width` columns with terminal sequences stripped. The first row begins with
/// `first`, later rows with `indent`, so continuation rows line up under the text.
fn wrapped(
    text: &str,
    first: &str,
    indent: &str,
    width: usize,
    style: Style,
) -> Vec<Line<'static>> {
    let body = width.saturating_sub(visible_width(indent)).max(1);
    wrap_text_with_ansi(&strip_terminal_sequences(text), body)
        .into_iter()
        .enumerate()
        .map(|(row, text)| {
            let prefix = if row == 0 { first } else { indent };
            Line::styled(format!("{prefix}{text}"), style)
        })
        .collect()
}

/// One answer-editor line, and the cursor's display column when `cursor` is set. The first line
/// begins with the editor prompt and later lines with blanks of its width. The cursor cell is
/// drawn reversed. The line scrolls by display width, so the cursor and the text beside it stay
/// on screen when the glyphs are wide.
fn editor_row(
    text: &str,
    cursor: Option<usize>,
    first_line: bool,
    width: usize,
    look: &Look,
) -> (Line<'static>, usize) {
    let prompt_width = visible_width(&look.theme.ask_editor_prompt);
    let lead = if first_line {
        look.theme.ask_editor_prompt.clone()
    } else {
        " ".repeat(prompt_width)
    };
    let room = width.saturating_sub(prompt_width).max(1);
    let Some(col) = cursor else {
        return (
            Line::raw(format!(
                "{lead}{}",
                cut(text, room, &look.theme.select_ellipsis)
            )),
            0,
        );
    };
    let chars: Vec<char> = text.chars().collect();
    let col = col.min(chars.len());
    let at = chars
        .get(col)
        .map_or_else(|| " ".to_owned(), char::to_string);
    let at_w = visible_width(&at);
    let mut start = col;
    let mut before_w = 0;
    while start > 0 {
        let w = visible_width(&chars[start - 1].to_string());
        if before_w + w + at_w > room {
            break;
        }
        start -= 1;
        before_w += w;
    }
    let before: String = chars[start..col].iter().collect();
    let after: String = chars.iter().skip(col + 1).collect();
    let after = cut(
        &after,
        room.saturating_sub(before_w + at_w),
        &look.theme.select_ellipsis,
    );
    let at_col = prompt_width + before_w;
    let line = Line::from(vec![
        Span::raw(lead),
        Span::raw(before),
        Span::styled(
            at,
            Style::default().add_modifier(look.ask_edit_cursor_style),
        ),
        Span::raw(after),
    ]);
    (line, at_col)
}

fn help_row(text: &str, width: usize, look: &Look) -> Line<'static> {
    Line::styled(
        cut(text, width, &look.theme.select_ellipsis),
        Style::default().fg(Color::Indexed(look.theme.select_description)),
    )
}

/// Questions, labels and descriptions come from the model. A picker row never holds a line break.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}
