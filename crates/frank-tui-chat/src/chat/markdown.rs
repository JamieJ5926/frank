use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::look::Look;
use super::selection::{Join, Row, clamp_col};
use super::table::table_rows;
use super::transcript::{
    Ink, PlanBlock, code_chunks, code_room, diagram_lines, fg, gutter, gutter_row, hanging,
    heading_marks, item_indent, item_prefix, quote_bar, quote_prefixes, rule_row, wrapped_rows,
};
use frank_tui::visible_width;

/// Paints an assistant reply's planned markdown blocks, word-wrapped to the width. The stream
/// cursor, when set, follows the last row.
pub(super)
fn markdown_rows(
    blocks: &[PlanBlock],
    look: &Look,
    ink: Ink,
    width: u16,
    cursor: bool,
) -> Vec<Row> {
    let width = usize::from(width);
    let gutter_width = visible_width(&gutter(look));
    let mut lines: Vec<Row> = Vec::new();
    for block in blocks {
        match block {
            PlanBlock::Blank => lines.push(gutter_row(look, ink.label)),
            PlanBlock::Rule => lines.push(rule_row(look, width, ink.label)),
            PlanBlock::Heading {
                level,
                cells,
                blank_after,
                item,
            } => {
                let marks = heading_marks(look, usize::from(*level));
                let indent = item_indent(look, *item);
                let (head, _) = hanging(look, &indent);
                let (_, rest) = hanging(look, &(indent + &marks));
                let start = visible_width(&head);
                let head = [Span::styled(head, fg(ink.label)), marks_span(look, marks)];
                lines.extend(wrapped_rows(
                    cells,
                    &head,
                    &rest,
                    start,
                    look,
                    heading_ink(look, ink, *level),
                    width,
                    false,
                ));
                if look.theme.heading_blank_after && *blank_after {
                    lines.push(gutter_row(look, ink.label));
                }
            }
            PlanBlock::Paragraph { rows, item } => {
                let (head, rest) = hanging(look, &item_indent(look, *item));
                let start = visible_width(&head);
                let head = [Span::styled(head, fg(ink.label))];
                for row in rows {
                    lines.extend(wrapped_rows(row, &head, &rest, start, look, ink, width, false));
                }
            }
            PlanBlock::Item {
                indent,
                marker,
                digits,
                rows,
            } => {
                let prefix = item_prefix(look, *indent, marker, *digits);
                let (head, rest) = hanging(look, &prefix);
                let head = [Span::styled(head, fg(ink.label))];
                // A continuation line starts under the item's text, as a wrapped row does.
                let under = [Span::styled(rest.clone(), fg(ink.label))];
                for (index, row) in rows.iter().enumerate() {
                    let head = if index == 0 { &head } else { &under };
                    lines.extend(wrapped_rows(
                        row,
                        head,
                        &rest,
                        gutter_width,
                        look,
                        ink,
                        width,
                        false,
                    ));
                }
            }
            PlanBlock::Quote {
                rows,
                blank_after,
                item,
            } => {
                let indent = item_indent(look, *item);
                let quote_ink = Ink {
                    label: ink.label,
                    text: look.theme.quote_colour,
                    code: ink.code,
                    text_style: Modifier::empty(),
                };
                for row in rows {
                    let (head, rest) = quote_prefixes(look, &indent, row);
                    let start = visible_width(&quote_bar(look, &indent, row.depth));
                    let mut head = vec![Span::styled(head, fg(ink.label))];
                    let row_ink = match row.heading {
                        Some(level) => {
                            let marks = heading_marks(look, usize::from(level));
                            head.push(marks_span(look, marks));
                            heading_ink(look, ink, level)
                        }
                        None => quote_ink,
                    };
                    lines.extend(wrapped_rows(
                        &row.cells, &head, &rest, start, look, row_ink, width, false,
                    ));
                }
                if look.theme.quote_blank_after && *blank_after {
                    lines.push(gutter_row(look, ink.label));
                }
            }
            PlanBlock::Code {
                lang,
                lines: code_lines,
                item,
            } => {
                let indent = item_indent(look, *item);
                let (rail, _) = hanging(look, &indent);
                let width = width.saturating_sub(indent.len());
                if let Some(diagram) =
                    diagram_lines(look, lang.as_deref(), code_lines, width, !cursor)
                {
                    let start = visible_width(&rail);
                    lines.extend(diagram.into_iter().map(|row| {
                        Row::text(
                            Line::from(vec![
                                Span::styled(rail.clone(), fg(ink.label)),
                                Span::styled(row, fg(ink.text)),
                            ]),
                            start,
                            Join::Line,
                        )
                    }));
                    continue;
                }
                if look.redesign {
                    lines.extend(redesign_code_rows(
                        look,
                        ink,
                        lang.as_deref(),
                        code_lines,
                        &rail,
                        width,
                    ));
                    continue;
                }
                let mut top = format!("{rail}{}", look.theme.code_top_edge);
                if let Some(lang) = lang {
                    top.push_str(lang);
                }
                lines.push(Row::chrome(Line::from(Span::styled(top, fg(ink.label)))));
                let code_style = Style::default()
                    .fg(Color::Indexed(look.theme.inline_code))
                    .bg(Color::Indexed(look.theme.inline_code_bg));
                let body_gutter = format!("{rail}{}", look.theme.code_gutter);
                let continuation = format!("{rail}{}", look.theme.code_continuation);
                let room = code_room(look, width);
                for code in code_lines {
                    for (index, chunk) in code_chunks(code, room).into_iter().enumerate() {
                        let (prefix, join) = if index == 0 {
                            (&body_gutter, Join::Line)
                        } else {
                            (&continuation, Join::Glue)
                        };
                        lines.push(Row::text(
                            Line::from(vec![
                                Span::styled(prefix.clone(), fg(ink.label)),
                                Span::styled(chunk, code_style),
                            ]),
                            visible_width(prefix),
                            join,
                        ));
                    }
                }
                lines.push(Row::chrome(Line::from(Span::styled(
                    format!("{rail}{}", look.theme.code_bottom_edge),
                    fg(ink.label),
                ))));
            }
            PlanBlock::Table { table, item } => {
                let indent = item_indent(look, *item);
                let rows = table_rows(table, look, ink, width.saturating_sub(indent.len()));
                lines.extend(rows.into_iter().map(|row| indented(row, &indent, ink)));
            }
        }
    }
    if lines.is_empty() {
        lines.push(gutter_row(look, ink.label));
    }
    if let Some(last) = lines.last_mut().filter(|_| cursor) {
        last.line
            .spans
            .push(Span::styled(look.theme.stream_cursor.clone(), fg(ink.text)));
    }
    lines
}

/// `row` with a list item's `indent` after its first span, the gutter, and its text and links
/// moved right by as much.
fn indented(mut row: Row, indent: &str, ink: Ink) -> Row {
    if indent.is_empty() {
        return row;
    }
    let at = row.line.spans.len().min(1);
    row.line
        .spans
        .insert(at, Span::styled(indent.to_owned(), fg(ink.label)));
    let shift = clamp_col(indent.len());
    if row.map.join != Join::Skip {
        row.map.start = row.map.start.saturating_add(shift);
        row.map.end = row.map.end.saturating_add(shift);
    }
    for link in &mut row.links {
        link.start = link.start.saturating_add(shift);
        link.end = link.end.saturating_add(shift);
    }
    row
}

/// A heading's `#` marks, in the heading colour and the marks' own style.
fn marks_span(look: &Look, marks: String) -> Span<'static> {
    Span::styled(
        marks,
        fg(look.theme.heading_colour).add_modifier(look.heading_marks_style),
    )
}

/// The colours and style of a heading's text.
fn heading_ink(look: &Look, ink: Ink, level: u8) -> Ink {
    Ink {
        label: ink.label,
        text: look.theme.heading_colour,
        code: look.theme.heading_colour,
        text_style: match level {
            1 => look.heading1_style,
            2 => look.heading2_style,
            _ => look.heading3_style,
        },
    }
}

/// A fenced code block under the redesign: a panel filled with `codeBg` to the text width, with
/// no frame glyphs. Its first row carries the dim language label when the fence names one, its
/// last row is blank, and the code body rows between them are indented four cells and padded on
/// both sides with the panel background. `rail` is what precedes the panel, and `width` is the
/// pane less a list item's indent.
fn redesign_code_rows(
    look: &Look,
    ink: Ink,
    lang: Option<&str>,
    code_lines: &[String],
    rail: &str,
    width: usize,
) -> Vec<Row> {
    let rail_width = visible_width(rail);
    let panel_width = width.saturating_sub(visible_width(&gutter(look)));
    let bg = Style::default().bg(Color::Indexed(look.theme.code_bg));
    let mut rows = Vec::new();

    let label_style = fg(look.theme.notice)
        .add_modifier(look.italic_style)
        .bg(Color::Indexed(look.theme.code_bg));
    let mut top = vec![
        Span::styled(rail.to_owned(), fg(ink.label)),
        Span::styled("  ".to_owned(), bg),
    ];
    let mut used = 2;
    if let Some(lang) = lang {
        used += visible_width(lang);
        top.push(Span::styled(lang.to_owned(), label_style));
    }
    let fill = panel_width.saturating_sub(used);
    if fill > 0 {
        top.push(Span::styled(" ".repeat(fill), bg));
    }
    rows.push(Row::chrome(Line::from(top)));

    let code_style = fg(look.theme.inline_code).bg(Color::Indexed(look.theme.code_bg));
    let room = code_room(look, width);
    for code in code_lines {
        for (index, chunk) in code_chunks(code, room).into_iter().enumerate() {
            let join = if index == 0 {
                Join::Line
            } else {
                Join::Glue
            };
            let chunk_width = visible_width(&chunk);
            let mut spans = vec![
                Span::styled(rail.to_owned(), fg(ink.label)),
                Span::styled("  ".to_owned(), bg),
            ];
            spans.push(Span::styled(chunk, code_style));
            let used = 2 + chunk_width;
            let fill = panel_width.saturating_sub(used);
            if fill > 0 {
                spans.push(Span::styled(" ".repeat(fill), bg));
            }
            let start = rail_width + 2;
            rows.push(Row::within(Line::from(spans), start, start + chunk_width, join));
        }
    }

    rows.push(Row::chrome(Line::from(vec![
        Span::styled(rail.to_owned(), fg(ink.label)),
        Span::styled(" ".repeat(panel_width), bg),
    ])));
    rows
}
