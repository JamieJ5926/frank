use ratatui::text::{Line, Span};

use super::look::Look;
use super::selection::{Join, Row};
use super::transcript::{
    Cell, Ink, PlanTable, cells_width, count_cells, fg, gutter, gutter_row, link_runs, runs,
    span_cells, visible_cells, widest_cell, wrap_cells, wrapped_height, wrapped_rows,
};
use frank_tui::markdown::{self, Align};
use frank_tui::visible_width;

/// The rows of a pipe table. Each cell is styled inline markdown wrapped inside its column, and a
/// table row is as tall as its tallest cell. When the pane cannot give every column a readable
/// width (see `column_widths`), each row is drawn as a record of `Header: value` lines, with a
/// blank line between records. A table with no body rows is then its header text, `a | b`.
///
/// Both forms count the same logical lines for the reading place (`Row::continued`): one for the
/// header and one for each body row. Records paint no header row, so the first record's first
/// field stands for the header and its second field for the first body row.
pub(super)
fn table_rows(table: &PlanTable, look: &Look, ink: Ink, width: usize) -> Vec<Row> {
    let rail = gutter(look);
    let rail_width = visible_width(&rail);
    let room = table_room(look, table.headers.len(), width);
    let (header, body) = visible_table(table, look);
    let Some(widths) = column_widths(&header, &body, room) else {
        let head = [Span::styled(rail.clone(), fg(ink.label))];
        let paragraph = |cells: &[Cell], rest: &str| {
            wrapped_rows(cells, &head, rest, rail_width, look, ink, width, false)
        };
        if body.is_empty() {
            return paragraph(
                &span_cells(&markdown::parse_inline(&table.header_text), false, false),
                &rail,
            );
        }
        let rest = format!("{rail}{RECORD_INDENT}");
        let mut lines = Vec::new();
        for (index, row) in body.iter().enumerate() {
            if index > 0 {
                let mut blank = gutter_row(look, ink.label);
                blank.continued = true;
                lines.push(blank);
            }
            for (column, field) in record_fields(&header, row).enumerate() {
                let starts_line = column == 0 || (index == 0 && column == 1);
                let mut rows = paragraph(&field, &rest);
                for (at, painted) in rows.iter_mut().enumerate() {
                    painted.continued = at > 0 || !starts_line;
                }
                lines.extend(rows);
            }
        }
        return lines;
    };
    let head_ink = Ink {
        text: look.theme.heading_colour,
        ..ink
    };
    let (top, rule, bottom) = if look.redesign {
        (
            ['╭', '┬', '╮'],
            ['├', '┼', '┤'],
            ['╰', '┴', '╯'],
        )
    } else {
        (
            ['┌', '┬', '┐'],
            ['├', '┼', '┤'],
            ['└', '┴', '┘'],
        )
    };
    let separator = if look.redesign {
        REDESIGN_COLUMN_SEPARATOR
    } else {
        look.theme.table_column_separator.as_str()
    };
    let aligns = table_aligns(&header, &body, &table.aligns, look);
    let mut lines = vec![Row::chrome(table_frame(
        &widths,
        separator,
        top,
        ink,
        look,
        &rail,
    ))];
    let mut head = table_row(&header, &aligns, &widths, look, head_ink, &rail);
    for line in &mut head {
        for span in &mut line.line.spans {
            span.style = span.style.add_modifier(look.table_header_style);
        }
    }
    lines.extend(head);
    lines.push(Row::chrome(table_frame(
        &widths,
        separator,
        rule,
        ink,
        look,
        &rail,
    )));
    for row in &body {
        lines.extend(table_row(row, &aligns, &widths, look, ink, &rail));
    }
    lines.push(Row::chrome(table_frame(
        &widths,
        separator,
        bottom,
        ink,
        look,
        &rail,
    )));
    lines
}

/// The rows `table_rows` gives at `width`, counted without building them. Keep this in step with
/// `table_rows`: the same column widths, the same records when there are none, the same rule row.
pub(super)
fn table_height(table: &PlanTable, look: &Look, width: usize) -> usize {
    let rail = gutter(look);
    let room = table_room(look, table.headers.len(), width);
    let (header, body) = visible_table(table, look);
    let Some(widths) = column_widths(&header, &body, room) else {
        if body.is_empty() {
            return wrapped_height(
                &span_cells(&markdown::parse_inline(&table.header_text), false, false),
                look,
                &rail,
                width,
                false,
            );
        }
        let rest = format!("{rail}{RECORD_INDENT}");
        let fields: usize = body
            .iter()
            .flat_map(|row| record_fields(&header, row))
            .map(|field| wrapped_height(&field, look, &rest, width, false))
            .sum();
        return fields + body.len() - 1;
    };
    cells_height(&header, &widths)
        + 3
        + body
            .iter()
            .map(|row| cells_height(row, &widths))
            .sum::<usize>()
}

/// The indent of a record field's continuation rows.
const RECORD_INDENT: &str = "  ";

/// The longest word, in cells, a grid column must keep whole. A table whose columns cannot all
/// keep their longest word up to this is drawn as records.
const GRID_WORD_CELLS: usize = 10;

/// One body row as its `Header: value` paragraphs, a column each.
fn record_fields<'a>(
    header: &'a [Vec<Cell>],
    row: &'a [Vec<Cell>],
) -> impl Iterator<Item = Vec<Cell>> + 'a {
    let colon = span_cells(&markdown::parse_inline(": "), false, false);
    header.iter().zip(row).map(move |(label, value)| {
        let mut field = label.clone();
        field.extend_from_slice(&colon);
        field.extend_from_slice(value);
        field
    })
}

/// The table's cells with the hyperlink-only text removed, as they paint.
fn visible_table(table: &PlanTable, look: &Look) -> (Vec<Vec<Cell>>, Vec<Vec<Vec<Cell>>>) {
    let header = table
        .headers
        .iter()
        .map(|cell| visible_cells(cell, look).into_owned())
        .collect();
    let body = table
        .body
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| visible_cells(cell, look).into_owned())
                .collect()
        })
        .collect();
    (header, body)
}

/// The room a table's cells share: the pane less the rail and the frame and separators around them.
fn table_room(look: &Look, columns: usize, width: usize) -> usize {
    let (separator, left_edge) = if look.redesign {
        (REDESIGN_COLUMN_SEPARATOR, REDESIGN_EDGE_LEFT)
    } else {
        (
            look.theme.table_column_separator.as_str(),
            look.theme.table_edge_left.as_str(),
        )
    };
    let joins = visible_width(separator) * columns.saturating_sub(1)
        + visible_width(left_edge)
        + visible_width(TABLE_EDGE_RIGHT);
    width.saturating_sub(visible_width(&gutter(look)) + joins)
}

/// The frame drawn after the last cell of every table row; the left frame is `table_edge_left`.
const TABLE_EDGE_RIGHT: &str = " │";

/// The redesign's left frame: one space of padding after the vertical bar, as the right frame
/// and column separator already carry one before and after their bars.
const REDESIGN_EDGE_LEFT: &str = "│ ";

/// The redesign's column separator: a vertical bar with one space of padding on each side.
const REDESIGN_COLUMN_SEPARATOR: &str = " │ ";

/// The alignments a table draws with. Under the redesign a column whose cell text parses as a
/// number is right-aligned; otherwise the table's own alignments are kept.
fn table_aligns(
    header: &[Vec<Cell>],
    rows: &[Vec<Vec<Cell>>],
    aligns: &[Align],
    look: &Look,
) -> Vec<Align> {
    if !look.redesign {
        return aligns.to_vec();
    }
    aligns
        .iter()
        .enumerate()
        .map(|(col, &align)| {
            let numeric = header
                .get(col)
                .into_iter()
                .chain(rows.iter().filter_map(|row| row.get(col)))
                .any(|cells| cell_is_number(cells));
            if numeric { Align::Right } else { align }
        })
        .collect()
}

/// Whether a cell's text parses as a number.
fn cell_is_number(cells: &[Cell]) -> bool {
    let text: String = cells.iter().map(|cell| cell.ch).collect();
    text.trim().parse::<f64>().is_ok()
}

/// One horizontal table frame: `[left, join, right]` at the two edges and between the columns,
/// with `─` filling each column to its width. The edges and the joins are as wide as the row's
/// table edges and column separator, and the join glyph sits on the separator's column bar, so
/// the frame is as wide as the rows.
fn table_frame(
    widths: &[usize],
    separator: &str,
    [left, join, right]: [char; 3],
    ink: Ink,
    look: &Look,
    rail: &str,
) -> Line<'static> {
    let sep_width = visible_width(separator);
    let bar = separator
        .chars()
        .position(|c| c != ' ')
        .unwrap_or(sep_width / 2);
    let join_fill = if sep_width == 0 {
        String::new()
    } else {
        format!(
            "{}{join}{}",
            "─".repeat(bar),
            "─".repeat(sep_width - bar - 1)
        )
    };
    let fill = widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join(&join_fill);
    let left_edge = if look.redesign {
        REDESIGN_EDGE_LEFT
    } else {
        look.theme.table_edge_left.as_str()
    };
    let edge = visible_width(left_edge);
    let lead = if edge == 0 {
        String::new()
    } else {
        format!("{left}{}", "─".repeat(edge - 1))
    };
    let border_colour = if look.redesign {
        look.theme.table_border
    } else {
        look.theme.rule_colour
    };
    Line::from(vec![
        Span::styled(rail.to_owned(), fg(ink.label)),
        Span::styled(format!("{lead}{fill}─{right}"), fg(border_colour)),
    ])
}

/// The rows a table row of `cells` takes at `widths`: its tallest cell's wrapped rows.
fn cells_height(cells: &[Vec<Cell>], widths: &[usize]) -> usize {
    cells
        .iter()
        .zip(widths)
        .map(|(cell, &width)| count_cells(cell, width, false))
        .max()
        .unwrap_or(1)
}

/// The rows of one table row: each cell wrapped to its column, padded to the column's width
/// by its alignment, and joined by the separator, inside the frame. The frame and the separators
/// take the cells' colour. Each row carries the hyperlinks its cells hold.
fn table_row(
    cells: &[Vec<Cell>],
    aligns: &[Align],
    widths: &[usize],
    look: &Look,
    ink: Ink,
    rail: &str,
) -> Vec<Row> {
    let label = fg(ink.label);
    let row_colour = fg(ink.text);
    let border_colour = if look.redesign {
        fg(look.theme.table_border)
    } else {
        row_colour
    };
    let left_edge = if look.redesign {
        REDESIGN_EDGE_LEFT
    } else {
        look.theme.table_edge_left.as_str()
    };
    let separator = if look.redesign {
        REDESIGN_COLUMN_SEPARATOR
    } else {
        look.theme.table_column_separator.as_str()
    };
    let wrapped: Vec<Vec<(Vec<Cell>, Join)>> = cells
        .iter()
        .zip(widths)
        .map(|(cell, &width)| wrap_cells(cell, width, false))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    (0..height)
        .map(|index| {
            let mut spans = vec![
                Span::styled(rail.to_owned(), label),
                Span::styled(left_edge.to_owned(), border_colour),
            ];
            let mut links = Vec::new();
            let text_start = visible_width(rail) + visible_width(left_edge);
            let mut at = text_start;
            for (col, ((lines, align), &width)) in
                wrapped.iter().zip(aligns).zip(widths).enumerate()
            {
                if col > 0 {
                    spans.push(Span::styled(separator.to_owned(), border_colour));
                    at += visible_width(separator);
                }
                let cells = lines
                    .get(index)
                    .map_or(&[][..], |(cells, _)| cells.as_slice());
                let used = cells_width(cells);
                let pad = width.saturating_sub(used);
                let left = match align {
                    Align::Left => 0,
                    Align::Right => pad,
                    Align::Center => pad / 2,
                };
                spans.push(Span::styled(" ".repeat(left), row_colour));
                spans.extend(runs(cells, look, ink));
                spans.push(Span::styled(" ".repeat(pad - left), row_colour));
                links.extend(link_runs(cells, at + left, look));
                at += width;
            }
            let text_end = at;
            spans.push(Span::styled(TABLE_EDGE_RIGHT, border_colour));
            let mut row =
                Row::within(Line::from(spans), text_start, text_end, Join::Line).with_links(links);
            row.continued = index > 0;
            row
        })
        .collect()
}

/// Column widths for `room` cells. A table that fits keeps every column at its natural width.
/// One that does not takes cells from the widest column first, down to its longest word, and
/// only then breaks words longer than `GRID_WORD_CELLS`, so a short column is never squeezed to
/// make room for a long one. No column goes below its floor, its longest word up to
/// `GRID_WORD_CELLS` and never less than its widest character, which a narrower one would paint
/// past its frame: `None` when those floors together do not fit `room`.
fn column_widths(header: &[Vec<Cell>], rows: &[Vec<Vec<Cell>>], room: usize) -> Option<Vec<usize>> {
    let column = |col: usize| rows.iter().map(move |row| &row[col]).chain([&header[col]]);
    let natural: Vec<usize> = (0..header.len())
        .map(|col| {
            column(col)
                .map(|cell| cells_width(cell))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    let widest: Vec<usize> = (0..header.len())
        .map(|col| {
            column(col)
                .map(|cell| widest_cell(cell))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    let longest_word: Vec<usize> = (0..header.len())
        .map(|col| {
            column(col)
                .flat_map(|cell| {
                    cell.split(|cell| cell.ch == ' ')
                        .map(cells_width)
                })
                .max()
                .unwrap_or(0)
                .clamp(1, natural[col])
        })
        .collect();
    let floors: Vec<usize> = longest_word
        .iter()
        .zip(&widest)
        .map(|(&word, &widest)| word.min(GRID_WORD_CELLS).max(widest))
        .collect();
    if floors.iter().sum::<usize>() > room {
        return None;
    }
    let mut widths = natural;
    let mut sum: usize = widths.iter().sum();
    for floor in [&longest_word, &floors] {
        while sum > room {
            let Some(col) = (0..widths.len())
                .filter(|&col| widths[col] > floor[col])
                .max_by_key(|&col| widths[col])
            else {
                break;
            };
            widths[col] -= 1;
            sum -= 1;
        }
    }
    Some(widths)
}
