use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::look::Look;
use super::model::{CardBody, ImageRead, PastedImage, ToolCard};
use super::selection::{Join, Row};
use super::tool_card::Piece;
use super::transcript::{fg, gutter, half_cell, image_caption, kitty_placed, thumb_rows};
use frank_tui::kitty_image::{ensure_transmitted, id_colour, placeholder, placement_colour};
use frank_tui::{truncate_plain, visible_width};

/// The rows a user message's pasted images draw under its text: each image's caption, then its
/// thumbnail as half-cell rows, or one dim line when the terminal cannot draw it. Under the
/// redesign each image draws one line of its facts and a framed size card. `image_height` counts
/// the redesign rows (7 per image) under `look.redesign` and the classic rows otherwise.
pub(super)
fn image_rows(images: &[PastedImage], look: &Look, width: u16) -> Vec<Row> {
    if look.redesign {
        return redesign_image_rows(images, look, width);
    }
    let rail = gutter(look);
    let start = visible_width(&rail);
    let dim = fg(look.theme.timestamp);
    let room = usize::from(width).saturating_sub(start);
    let mut rows = Vec::new();
    for image in images {
        let caption = image_caption(image);
        rows.push(Row::text(
            Line::from(vec![
                Span::styled(rail.clone(), dim),
                Span::styled(caption, dim),
            ]),
            start,
            Join::Line,
        ));
        if kitty_placed(image) {
            let thumb = thumb_rows(image);
            ensure_transmitted(image.kitty_id, &image.png_base64, image.thumb_w, thumb);
            let style = Style::default()
                .fg(id_colour(image.kitty_id))
                .underline_color(placement_colour());
            // Clipped to the room the half-cell path has, so a narrow pane crops the image as it does.
            let shown = image.thumb_w.min(u16::try_from(room).unwrap_or(u16::MAX));
            for row in 0..thumb {
                let mut spans = vec![Span::raw(rail.clone())];
                for col in 0..shown {
                    spans.push(Span::styled(placeholder(row, col), style));
                }
                rows.push(Row::chrome(Line::from(spans)));
            }
            continue;
        }
        if !half_cell(image) {
            rows.push(Row::text(
                Line::from(vec![
                    Span::styled(rail.clone(), dim),
                    Span::styled("[image]", dim),
                ]),
                start,
                Join::Line,
            ));
            continue;
        }
        let height = usize::from(image.thumb_h);
        let cols = usize::from(image.thumb_w).min(room);
        let pixel = |x: usize, y: usize| {
            let at = (y * usize::from(image.thumb_w) + x) * 3;
            Color::Rgb(image.rgb[at], image.rgb[at + 1], image.rgb[at + 2])
        };
        for row in 0..height.div_ceil(2) {
            let upper = 2 * row;
            let lower = upper + 1;
            let mut spans = vec![Span::raw(rail.clone())];
            for x in 0..cols {
                let mut style = Style::default().fg(pixel(x, upper));
                if lower < height {
                    style = style.bg(pixel(x, lower));
                }
                spans.push(Span::styled("▀", style));
            }
            rows.push(Row::text(Line::from(spans), start, Join::Line));
        }
    }
    rows
}

/// The redesign's pasted-image rows: one line of the image's facts, then its size card under a
/// `┃` user bar. A pasted image carries no filename, so the one-line row uses its mime type and
/// the card is titled `image`.
fn redesign_image_rows(images: &[PastedImage], look: &Look, width: u16) -> Vec<Row> {
    let rail = gutter(look);
    let start = visible_width(&rail);
    let glyph_style = fg(look.theme.tool_kind);
    let arg_style = fg(look.theme.tool_arg);
    let dot_style = fg(look.theme.rule_colour);
    let mut rows = Vec::new();
    for image in images {
        let size = media_size(image.bytes);
        let dimensions = format!("{}×{}", image.width, image.height);
        rows.push(Row::text(
            Line::from(vec![
                Span::raw(rail.clone()),
                Span::styled(format!("{} ", look.theme.media_glyph), glyph_style),
                Span::styled(image.mime.clone(), arg_style),
                Span::styled(" · ", dot_style),
                Span::styled(dimensions, arg_style),
                Span::styled(" · ", dot_style),
                Span::styled(size.clone(), arg_style),
            ]),
            start,
            Join::Line,
        ));
        let card_dimensions = format!("{} × {}", image.width, image.height);
        let card_caption = format!("image · {size}");
        rows.extend(size_card(
            "image",
            &card_dimensions,
            &card_caption,
            look,
            width,
            &rail,
        ));
    }
    rows
}

/// A `read` image's facts for the fold row: `mime · W×H · size`, the same facts
/// `redesign_image_rows` draws for a pasted image.
pub(super) fn image_facts(image: &ImageRead) -> String {
    format!("{} · {}×{} · {}", image.mime, image.width, image.height, media_size(image.bytes))
}

/// The redesign rows for a `read` call on an image: when the active model took no image input, a
/// dim row naming that model and why the image was not sent. The image's facts are drawn on the
/// fold row by `image_facts`.
pub(super) fn image_read_rows(image: &ImageRead, look: &Look) -> Vec<Row> {
    let rail = gutter(look);
    let start = visible_width(&rail);
    let mut rows = Vec::new();
    if let Some(model) = &image.not_sent {
        let dim = fg(look.theme.tool_more);
        rows.push(Row::text(
            Line::from(vec![
                Span::raw(rail.clone()),
                Span::styled(format!("{} ", look.theme.media_glyph), dim),
                Span::styled(format!("not sent: {model} takes no image input"), dim),
            ]),
            start,
            Join::Line,
        ));
    }
    rows
}

/// The redesign rows an image `read` card adds below its fold row: when the active model took no
/// image input, its not-sent row. Each carries a finished row, drawn as is.
pub(super) fn media_pieces(card: &ToolCard, look: &Look) -> Vec<Piece> {
    let CardBody::Image(image) = &card.body else {
        return Vec::new();
    };
    image_read_rows(image, look)
        .into_iter()
        .map(|row| {
            let text = row
                .line
                .spans
                .iter()
                .map(|span| span.content.to_string())
                .collect();
            Piece {
                lead: String::new(),
                lead_colour: look.theme.tool_body,
                text,
                colour: look.theme.tool_body,
                bg: None,
                needle: None,
                gutter: 0,
                join: Join::Line,
                indent: 0,
                context: false,
                target: None,
                row: Some(row),
            }
        })
        .collect()
}

/// `bytes` in B, or KB or MB with one decimal, as the redesign's media rows show it.
fn media_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * KB;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// `text` centred in `width` columns, clipped with `ellipsis` when wider, and the left gap and
/// shown width so the row's selection map covers only the text.
fn centered(text: &str, width: usize, ellipsis: &str) -> (String, usize, usize) {
    let shown = truncate_plain(text, width, ellipsis);
    let shown_w = visible_width(&shown);
    let gap = width.saturating_sub(shown_w);
    let left = gap / 2;
    let right = gap - left;
    (
        format!("{}{}{}", " ".repeat(left), shown, " ".repeat(right)),
        left,
        shown_w,
    )
}

/// The redesign's pasted-image card: the rounded `╭─ name ─╮` top edge, a blank row, the `W × H`
/// value, the `image · size` line, a blank row and the rounded bottom, each under the user bar.
fn size_card(
    name: &str,
    dimensions: &str,
    caption: &str,
    look: &Look,
    width: u16,
    rail: &str,
) -> Vec<Row> {
    let bar = format!("{} ", look.theme.user_bar);
    let prefix_w = visible_width(rail) + visible_width(&bar);
    let room = usize::from(width).saturating_sub(prefix_w);
    let inner = 24.min(room.saturating_sub(2));
    let border = fg(look.theme.rule_colour);
    let bar_style = fg(look.theme.user_label);
    let text_style = fg(look.theme.notice);
    let vertical = look.theme.frame_vertical.as_str();
    let horizontal = look.theme.frame_horizontal.as_str();
    let glyph_w = visible_width(horizontal).max(1);
    let rule = |cells: usize| {
        format!(
            "{}{}",
            horizontal.repeat(cells / glyph_w),
            " ".repeat(cells % glyph_w)
        )
    };
    let mut rows = Vec::new();
    let title = truncate_plain(name, inner, &look.theme.ellipsis);
    let title_cells = glyph_w + 1 + visible_width(&title) + 1;
    let top_inner = if title_cells <= inner {
        format!(
            "{} {} {}",
            horizontal,
            title,
            rule(inner - title_cells)
        )
    } else {
        rule(inner)
    };
    rows.push(Row::chrome(Line::from(vec![
        Span::raw(rail.to_owned()),
        Span::styled(bar.clone(), bar_style),
        Span::styled(
            format!(
                "{}{}{}",
                look.theme.frame_top_left, top_inner, look.theme.frame_top_right
            ),
            border,
        ),
    ])));
    let blank = |inner: usize| -> Row {
        Row::chrome(Line::from(vec![
            Span::raw(rail.to_owned()),
            Span::styled(bar.clone(), bar_style),
            Span::styled(vertical.to_owned(), border),
            Span::raw(" ".repeat(inner)),
            Span::styled(vertical.to_owned(), border),
        ]))
    };
    rows.push(blank(inner));
    for text in [dimensions, caption] {
        let (padded, left, shown_w) = centered(text, inner, &look.theme.ellipsis);
        let line = Line::from(vec![
            Span::raw(rail.to_owned()),
            Span::styled(bar.clone(), bar_style),
            Span::styled(vertical.to_owned(), border),
            Span::styled(padded, text_style),
            Span::styled(vertical.to_owned(), border),
        ]);
        let from = prefix_w + 1 + left;
        rows.push(Row::within(line, from, from + shown_w, Join::Line));
    }
    rows.push(blank(inner));
    rows.push(Row::chrome(Line::from(vec![
        Span::raw(rail.to_owned()),
        Span::styled(bar.clone(), bar_style),
        Span::styled(
            format!(
                "{}{}{}",
                look.theme.frame_bottom_left,
                rule(inner),
                look.theme.frame_bottom_right
            ),
            border,
        ),
    ])));
    rows
}
