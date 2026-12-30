//! Startup wordmark: the word FRANK in the [`Lettering`] a setting names.
//!
//! [`Lettering::lines`] returns the wordmark as transcript rows: a header, a dim rule, then the
//! letters in the widest [`Cut`] that fits the area's width and height. No cell is written into:
//! the caller places these rows in the transcript, so a card drawn over the transcript keeps its
//! cells.

use std::str::FromStr;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::pixel::SEXTANTS;
use ratatui::text::{Line, Span};

use crate::fx::{SEXT6_ROMAN, SEXT9_ROMAN, UnknownName};
use crate::utils::truncate_plain;

#[derive(Debug, Clone, Copy)]
pub struct Header<'a> {
    pub first: &'a str,
    pub second: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub mark: Color,
    pub dim: Color,
}

/// The lettering the startup wordmark is drawn in: the `fx.startup.wordmark` setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lettering {
    /// Pixel-serif letters in sextant cells.
    #[default]
    Serif,
    /// Solid block letters.
    Block,
}

impl FromStr for Lettering {
    type Err = UnknownName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "serif" => Ok(Self::Serif),
            "block" => Ok(Self::Block),
            _ => Err(UnknownName(s.to_owned())),
        }
    }
}

/// Header rows `lines` draws above the letter rows: the header's two lines and the rule.
const HEADER_ROWS: u16 = 3;

/// Full cut, one table row per letter row. `#` is a solid cell, ' ' is empty.
/// Letters are F, R, A, N, K; rows of one letter are padded to the same width.
const FULL: [[&str; 6]; 5] = [
    [
        "#########",
        "###      ",
        "###      ",
        "######## ",
        "###      ",
        "###      ",
    ],
    [
        "######## ",
        "###  ### ",
        "###  ### ",
        "######## ",
        "###   ###",
        "###    ##",
    ],
    [
        "   ####   ",
        "  ##  ##  ",
        " ###  ### ",
        " ######## ",
        "##      ##",
        "###    ###",
    ],
    [
        "####    ##",
        "## ##   ##",
        "##  ##  ##",
        "##   ## ##",
        "##    ####",
        "##     ###",
    ],
    [
        "###    ## ",
        "###   ##  ",
        "###  ##   ",
        "#####     ",
        "### ##    ",
        "###  ##   ",
    ],
];

/// Narrow cut, already in half-block glyphs: `▀` fills the top half of a cell, `▄` the bottom.
/// Letters are F, R, A, N, K, as in [`FULL`].
const NARROW: [[&str; 3]; 5] = [
    ["█▀▀▀▀", "█▀▀▀ ", "█    "],
    ["█▀▀▀▄", "█▀▀█ ", "█   █"],
    ["▄▀▀▀▄", "█▀▀▀█", "█   █"],
    ["█▄  █", "█ ▀▄█", "█   █"],
    ["█  ▄▀", "█▀▀▄ ", "█   █"],
];

/// One drawn size of the letters.
#[derive(Clone, Copy)]
enum Cut {
    /// A pixel bitmap, `.` empty and any other byte lit. Each 2x3 pixels are one [`SEXTANTS`] cell.
    Pixels(&'static [&'static str]),
    /// [`FULL`].
    Block,
    /// [`NARROW`].
    HalfBlock,
}

impl Cut {
    /// Cells across the letters.
    fn columns(self) -> u16 {
        match self {
            Self::Pixels(bitmap) => (bitmap[0].len() / 2) as u16,
            Self::Block => span(&FULL),
            Self::HalfBlock => span(&NARROW),
        }
    }

    /// Letter rows.
    fn rows(self) -> usize {
        match self {
            Self::Pixels(bitmap) => bitmap.len() / 3,
            Self::Block => FULL[0].len(),
            Self::HalfBlock => NARROW[0].len(),
        }
    }

    /// Columns to indent the letters by so they are centred in `width`. Zero when they are not
    /// narrower than `width`, so a narrow area never underflows.
    fn left_offset(self, width: u16) -> u16 {
        width.saturating_sub(self.columns()) / 2
    }

    /// One `Line` per letter row, indented by `pad`.
    fn lines(self, pad: &str, style: Style) -> Vec<Line<'static>> {
        match self {
            Self::Pixels(bitmap) => pixel_rows(bitmap, pad, style),
            Self::Block => mark_rows(&FULL, pad, style),
            Self::HalfBlock => mark_rows(&NARROW, pad, style),
        }
    }
}

impl Lettering {
    fn full(self) -> Cut {
        match self {
            Self::Serif => Cut::Pixels(&SEXT9_ROMAN),
            Self::Block => Cut::Block,
        }
    }

    fn narrow(self) -> Cut {
        match self {
            Self::Serif => Cut::Pixels(&SEXT6_ROMAN),
            Self::Block => Cut::HalfBlock,
        }
    }

    /// The cut drawn in an area `width` cells wide and `rows` rows tall: the full cut when it fits
    /// in both, else the narrow one, else the half-block cut, the narrowest of all.
    fn cut(self, width: u16, rows: usize) -> Cut {
        let room = rows.saturating_sub(usize::from(HEADER_ROWS));
        [self.full(), self.narrow()]
            .into_iter()
            .find(|cut| width >= cut.columns() && room >= cut.rows())
            .unwrap_or(Cut::HalfBlock)
    }

    /// Cells across the full cut.
    pub fn full_width(self) -> u16 {
        self.full().columns()
    }

    /// Cells across the narrow cut.
    pub fn narrow_width(self) -> u16 {
        self.narrow().columns()
    }

    /// The rect the letter rows of `lines(area.width, area.height, ..)` occupy when the transcript
    /// is drawn into `area` from its row `top`. The header rows come first, so the letters are
    /// transcript rows
    /// `HEADER_ROWS..HEADER_ROWS + rows`; the rect is those rows clipped to what `area` shows, so a
    /// scrolled or short transcript moves it up or shortens it, and it is empty once it scrolls away.
    /// The rect starts one row above the letters, at the dim rule, so the startup effect takes in the
    /// rule row. The rect is centred across `area`.
    pub fn logo_area(self, area: Rect, top: usize) -> Rect {
        let cut = self.cut(area.width, usize::from(area.height));
        let header = usize::from(HEADER_ROWS);
        let first = (header - 1).max(top);
        let end = (header + cut.rows()).min(top.saturating_add(usize::from(area.height)));
        Rect {
            x: area.x.saturating_add(cut.left_offset(area.width)),
            y: area.y.saturating_add((first - top) as u16),
            width: cut.columns().min(area.width),
            height: end.saturating_sub(first) as u16,
        }
    }

    /// The wordmark as transcript rows for an area `width` cells wide and `rows` rows tall, top to
    /// bottom: the header's first line (bold), its second line (dim), a dim rule, then the letter
    /// rows in `palette.mark`. Header lines are cut to the width with an ellipsis. Every row but the
    /// rule starts with the same left offset, so the letters are centred in `width`. Empty when
    /// `width` is 0.
    pub fn lines(
        self,
        width: u16,
        rows: usize,
        header: &Header,
        palette: &Palette,
    ) -> Vec<Line<'static>> {
        if width == 0 {
            return Vec::new();
        }
        let cut = self.cut(width, rows);
        let offset = cut.left_offset(width);
        let pad = " ".repeat(usize::from(offset));
        let text_cols = usize::from(width - offset);
        let mut out = vec![
            Line::from(Span::styled(
                format!("{pad}{}", truncate_plain(header.first, text_cols, "…")),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("{pad}{}", truncate_plain(header.second, text_cols, "…")),
                Style::default().fg(palette.dim),
            )),
            Line::from(Span::styled(
                "─".repeat(usize::from(width)),
                Style::default().fg(palette.dim),
            )),
        ];
        out.extend(cut.lines(&pad, Style::default().fg(palette.mark)));
        out
    }
}

/// Cells across a block cut, with one-cell gaps between letters.
fn span<const R: usize>(letters: &[[&str; R]]) -> u16 {
    let cells: usize = letters.iter().map(|letter| letter[0].chars().count()).sum();
    (cells + letters.len() - 1) as u16
}

/// One `Line` per three pixel rows of `bitmap`, indented by `pad`. Bit `2 * dy + dx` of a cell's mask
/// is its pixel at `(dx, dy)`, the order of [`SEXTANTS`].
fn pixel_rows(bitmap: &[&str], pad: &str, style: Style) -> Vec<Line<'static>> {
    bitmap
        .chunks_exact(3)
        .map(|rows| {
            let mut text = pad.to_owned();
            text.extend((0..rows[0].len() / 2).map(|cell| {
                let mut mask = 0;
                for (dy, row) in rows.iter().enumerate() {
                    for dx in 0..2 {
                        if row.as_bytes()[cell * 2 + dx] != b'.' {
                            mask |= 1 << (2 * dy + dx);
                        }
                    }
                }
                SEXTANTS[mask]
            }));
            Line::from(Span::styled(text, style))
        })
        .collect()
}

/// One `Line` per letter row, indented by `pad`. `#` is a solid cell; the narrow cut's half-blocks pass through.
fn mark_rows<const R: usize>(
    letters: &[[&str; R]],
    pad: &str,
    style: Style,
) -> Vec<Line<'static>> {
    (0..R)
        .map(|row| {
            let text: String = letters
                .iter()
                .map(|letter| letter[row].replace('#', "█"))
                .collect::<Vec<_>>()
                .join(" ");
            Line::from(Span::styled(format!("{pad}{text}"), style))
        })
        .collect()
}
