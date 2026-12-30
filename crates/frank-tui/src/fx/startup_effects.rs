//! The startup-wordmark glow sweep, letter drop and typewriter, plus the serif glyph tables, pixel
//! canvas and wordmark helpers the morph effects share. Each effect paints over the resting
//! wordmark for its preset's length and ends on the plain wordmark.

use super::*;
use ratatui::symbols::pixel::SEXTANTS;
use tachyonfx::Interpolatable;

/// The three startup-wordmark effects keep their own clock in ms. The entry's duration stretches
/// that clock over the whole effect, so a preset's duration sets the pace.
pub(super) const GLOW_SWEEP_MS: f32 = 600.0;
/// How far the glow front leads the sweep, and how many cells it trails behind.
const GLOW_LEAD: f32 = 3.0;
const GLOW_TRAIL: f32 = 14.0;
/// How far a lit letter leans from the mark colour towards `WARM`.
pub(super) const GLOW_MIX: f32 = 0.6;
pub(super) const WARM: Color = Color::Rgb(250, 238, 228);
const DROP_STAGGER_MS: f32 = 80.0;
const DROP_FALL_MS: f32 = 300.0;
const DROP_FLASH_MS: f32 = 100.0;
const TYPE_STRIKE_MS: f32 = 80.0;
const TYPE_INK_MS: f32 = 140.0;
const TYPE_HOLD_MS: f32 = 60.0;
const TYPE_COLLAPSE_MS: f32 = 100.0;
const TYPE_EXTEND_MS: f32 = 240.0;
const TYPE_COOL_MS: f32 = 320.0;
/// The typewriter's block cursor, in cells.
const CURSOR_W: u16 = 2;
/// The letters of the wordmark, in reading order, as the glyph bitmaps label them.
pub(super) const LETTERS: usize = 5;

/// The glowsweep: the entry's colour is the splash colour, and the resting wordmark's colour is read
/// from the frame each time, so the sweep recolours text only.
pub(super) fn glowsweep(splash: Color, duration: Duration, easing: Interpolation) -> Effect {
    fx::effect_fn_buf((), EffectTimer::new(duration, easing), move |_, ctx, buf| {
        // `done` is the timer's own end: an overshooting easing (backOut, elastic) passes 1.0 early.
        if ctx.timer.done() {
            return;
        }
        let alpha = ctx.timer.alpha().clamp(0.0, 1.0);
        let letters = letter_area(ctx.area);
        if let Some(mark) = mark_colour(buf, letters) {
            paint_glowsweep(buf, ctx.area, splash, mark, alpha * GLOW_SWEEP_MS);
        }
    })
}

/// The drop: each letter falls onto its place, staggered, and flashes warm as it lands. Serif letters
/// fall by pixel rows, block letters by half-rows.
pub(super) fn letters_fall(splash: Color, duration: Duration, easing: Interpolation) -> Effect {
    fx::effect_fn_buf((), EffectTimer::new(duration, easing), move |_, ctx, buf| {
        if ctx.timer.done() {
            return;
        }
        let alpha = ctx.timer.alpha().clamp(0.0, 1.0);
        let letters = letter_area(ctx.area);
        if let Some(mark) = mark_colour(buf, letters) {
            let total = |n: usize| (n - 1) as f32 * DROP_STAGGER_MS + DROP_FALL_MS + DROP_FLASH_MS;
            if let Some((roman, _)) = serif_cut(buf, letters) {
                paint_serif_fall(buf, letters, roman, splash, mark, alpha * total(LETTERS));
            } else {
                let runs = letter_runs(buf, letters);
                paint_letters_fall(buf, letters, &runs, splash, mark, alpha * total(runs.len()));
            }
        }
    })
}

/// The typewriter: a block cursor types the letters, collapses into the rule row, and the rule draws
/// out to both edges. Serif letters share cell columns, so they are typed from their bitmap; block
/// letters are typed by their column runs.
pub(super) fn typewriter(splash: Color, duration: Duration, easing: Interpolation) -> Effect {
    fx::effect_fn_buf((), EffectTimer::new(duration, easing), move |_, ctx, buf| {
        if ctx.timer.done() {
            return;
        }
        let alpha = ctx.timer.alpha().clamp(0.0, 1.0);
        let letters = letter_area(ctx.area);
        if let Some(mark) = mark_colour(buf, letters) {
            let total = |n: usize| n as f32 * TYPE_STRIKE_MS + TYPE_HOLD_MS + TYPE_COLLAPSE_MS + TYPE_COOL_MS;
            if let Some((roman, _)) = serif_cut(buf, letters) {
                paint_serif_type(buf, ctx.area, roman, splash, mark, alpha * total(LETTERS));
            } else {
                let runs = letter_runs(buf, letters);
                paint_typewriter(buf, ctx.area, &runs, splash, mark, alpha * total(runs.len()));
            }
        }
    })
}

/// The letter rows of the startup area, below the dim rule row at `area.y`. Ink is read from these
/// rows only: the rule is a full-width run of `─`, which would merge every letter into one run.
pub(super) fn letter_area(area: Rect) -> Rect {
    Rect {
        y: area.y.saturating_add(1),
        height: if area.height > 0 { area.height - 1 } else { 0 },
        ..area
    }
}

/// The resting wordmark's colour, read from its first inked cell in `area`.
pub(super) fn mark_colour(buf: &Buffer, area: Rect) -> Option<Color> {
    (area.top()..area.bottom())
        .flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)))
        .map(|p| &buf[p])
        .find(|c| c.symbol() != " ")
        .map(|c| c.fg)
}

/// The column runs of the wordmark in `area`: each letter is a run of columns with ink in some row.
fn letter_runs(buf: &Buffer, area: Rect) -> Vec<(u16, u16)> {
    let mut runs = Vec::new();
    let mut start = None;
    for x in area.left()..area.right() {
        let inked = (area.top()..area.bottom()).any(|y| buf[(x, y)].symbol() != " ");
        match (inked, start) {
            (true, None) => start = Some(x),
            (false, Some(s)) => {
                runs.push((s, x));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        runs.push((s, area.right()));
    }
    runs
}

fn cell(buf: &mut Buffer, x: u16, y: u16) -> Option<&mut ratatui::buffer::Cell> {
    buf.area.contains((x, y).into()).then(|| &mut buf[(x, y)])
}

fn half_block(top: bool, bottom: bool) -> &'static str {
    match (top, bottom) {
        (true, true) => "█",
        (true, false) => "▀",
        (false, true) => "▄",
        (false, false) => " ",
    }
}

/// Paints the glow sweep `t` ms into its [`GLOW_SWEEP_MS`] clock.
pub(super) fn paint_glowsweep(buf: &mut Buffer, area: Rect, splash: Color, mark: Color, t: f32) {
    let glow = mark.lerp(&WARM, GLOW_MIX);
    let p = Interpolation::QuadOut.alpha(t / GLOW_SWEEP_MS);
    let front = -GLOW_LEAD + p * (area.width as f32 + GLOW_TRAIL + GLOW_LEAD);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let c = &mut buf[(x, y)];
            if c.symbol() == " " {
                continue;
            }
            let d = front - (x - area.x) as f32;
            c.fg = if d < -GLOW_LEAD {
                splash
            } else if d < 0.0 {
                splash.lerp(&glow, (d + GLOW_LEAD) / GLOW_LEAD)
            } else if d < GLOW_TRAIL {
                glow.lerp(&mark, Interpolation::CubicOut.alpha(d / GLOW_TRAIL))
            } else {
                mark
            };
        }
    }
}

/// Where letter `i` of a drop is at `t`: how many of `steps` it still sits above its place, so its
/// bottom edge enters from the top first, and its colour.
fn letter_fall(i: usize, steps: i32, splash: Color, mark: Color, t: f32) -> (i32, Color) {
    let start = i as f32 * DROP_STAGGER_MS;
    let p = ((t - start) / DROP_FALL_MS).clamp(0.0, 1.0);
    let off = ((1.0 - Interpolation::CubicOut.alpha(p)) * steps as f32).round() as i32;
    let colour = if p < 1.0 {
        splash.lerp(&mark, p)
    } else {
        let glow = mark.lerp(&WARM, GLOW_MIX);
        glow.lerp(&mark, ((t - start - DROP_FALL_MS) / DROP_FLASH_MS).clamp(0.0, 1.0))
    };
    (off, colour)
}

/// The drop on the serif letters: each letter's pixels sit whole pixel rows above their place.
fn paint_serif_fall(buf: &mut Buffer, letters: Rect, roman: &[&str], splash: Color, mark: Color, t: f32) {
    let falls: [(i32, Color); LETTERS] =
        std::array::from_fn(|l| letter_fall(l, roman.len() as i32, splash, mark, t));
    let mut cv = Canvas::over(letters);
    for (x, y, l) in lit(roman) {
        let (off, colour) = falls[l];
        cv.set(x as i32, y as i32 - off, colour);
    }
    cv.blit(buf, letters.x, letters.y);
}

fn paint_letters_fall(buf: &mut Buffer, area: Rect, runs: &[(u16, u16)], splash: Color, mark: Color, t: f32) {
    let rows = area.height as i32;
    let half_rows = 2 * rows;
    for (i, &(x0, x1)) in runs.iter().enumerate() {
        let w = (x1 - x0) as usize;
        let (off, colour) = letter_fall(i, half_rows, splash, mark, t);
        // Snapshot the resting letter's inked halves first: its half-rows read other rows of the same letter.
        let mut inked = vec![(false, false); w * rows as usize];
        for row in 0..rows as usize {
            for col in 0..w {
                inked[row * w + col] = match buf[(x0 + col as u16, area.y + row as u16)].symbol() {
                    "▀" => (true, false),
                    "▄" => (false, true),
                    " " => (false, false),
                    _ => (true, true),
                };
            }
        }
        let lit = |h: i32, col: usize| {
            let src = h + off;
            if src < 0 || src >= half_rows {
                return false;
            }
            let (top, bottom) = inked[((src / 2) as usize) * w + col];
            if src % 2 == 0 { top } else { bottom }
        };
        for row in 0..rows {
            for col in 0..w {
                let sym = half_block(lit(2 * row, col), lit(2 * row + 1, col));
                let c = &mut buf[(x0 + col as u16, area.y + row as u16)];
                c.set_symbol(sym);
                c.fg = colour;
            }
        }
    }
}

fn paint_typewriter(buf: &mut Buffer, area: Rect, runs: &[(u16, u16)], splash: Color, mark: Color, t: f32) {
    let glow = mark.lerp(&WARM, GLOW_MIX);
    let letters = letter_area(area);
    let n = runs.len();
    let collapse_at = n as f32 * TYPE_STRIKE_MS + TYPE_HOLD_MS;
    let extend_at = collapse_at + TYPE_COLLAPSE_MS;
    for (i, &(x0, x1)) in runs.iter().enumerate() {
        let appear = (i + 1) as f32 * TYPE_STRIKE_MS;
        let ink = glow.lerp(&mark, ((t - appear) / TYPE_INK_MS).clamp(0.0, 1.0));
        for x in x0..x1 {
            for y in letters.top()..letters.bottom() {
                let c = &mut buf[(x, y)];
                if t < appear {
                    c.set_symbol(" ");
                } else if c.symbol() != " " {
                    c.fg = ink;
                }
            }
        }
    }
    let typed = ((t / TYPE_STRIKE_MS).floor() as usize).min(n);
    let cursor_x = if typed == 0 { area.x } else { runs[typed - 1].1 + 1 };
    let rule_y = area.y;
    if t < extend_at {
        for x in area.left()..area.right() {
            if let Some(c) = cell(buf, x, rule_y) {
                c.set_symbol(" ");
            }
        }
        let full = 2.0 * letters.height as f32;
        let height = if t < collapse_at {
            full
        } else {
            (1.0 - Interpolation::QuadIn.alpha((t - collapse_at) / TYPE_COLLAPSE_MS)) * full
        };
        let height = height.round() as usize;
        for row in 0..letters.height as usize {
            let sym = half_block(2 * row < height, 2 * row + 1 < height);
            if sym == " " {
                continue;
            }
            for dx in 0..CURSOR_W {
                if let Some(c) = cell(buf, cursor_x + dx, letters.y + row as u16) {
                    c.set_symbol(sym);
                    c.fg = glow;
                }
            }
        }
        if height == 0 {
            for dx in 0..CURSOR_W {
                if let Some(c) = cell(buf, cursor_x + dx, rule_y) {
                    c.set_symbol("─");
                    c.fg = glow;
                }
            }
        }
    } else {
        let e = Interpolation::QuartOut.alpha(((t - extend_at) / TYPE_EXTEND_MS).min(1.0));
        let colour = glow.lerp(&splash, ((t - extend_at) / TYPE_COOL_MS).clamp(0.0, 1.0));
        let centre = (cursor_x + CURSOR_W / 2) as f32;
        let left = centre - (centre - area.left() as f32) * e;
        let right = centre + (area.right() as f32 - centre) * e;
        for x in area.left()..area.right() {
            if let Some(c) = cell(buf, x, rule_y) {
                let xf = x as f32 + 0.5;
                if xf >= left && xf <= right {
                    c.set_symbol("─");
                    c.fg = colour;
                } else {
                    c.set_symbol(" ");
                }
            }
        }
    }
}

/// The four serif glyph bitmaps: pixel rows labelled by letter (`f`, `r`, `a`, `n`, `k`), `.` empty.
/// Every 2x3 pixel cell encodes as one [`SEXTANTS`] glyph. `wordmark` draws the resting letters from
/// the two roman cuts; the morph starts from the italics.
pub(crate) const SEXT6_ROMAN: [&str; 18] = [
    "......ff.fff.....................................................kkkkkk...........",
    "....ff....fff.......................................................kkk...........",
    "...fff....fff......................................................kkkk...........",
    "...ff......f.......................................................kkkk...........",
    "...ff..............................................................kkkk...........",
    "...fff.............................................................kkkk...........",
    "..fff..............................................................kkkk...........",
    "ffffffffff..rrrrr..rrrrr......aaaaaaa......nnnnnn..nnnnnnn.........kkkk....k.kkk..",
    "..fff..........rr.r...rrr....aa.....aa........nnn.n......nn........kkkk.....k.....",
    "..ffff........rrrr...rrrr...aaa.....aa........nnnn.......nnn.......kkkk...kk......",
    "..ffff........rrrr.....r....aaa.....aaa.......nnn........nnn.......kkk...k........",
    "..ffff........rrr..................aaaa.......nnn.......nnnn.......kkk.kkk........",
    "..ffff........rrr...............aaa.aaa.......nnn.......nnnn.......kkkkkkkk.......",
    "..ffff........rrrr...........aaa....aaa.......nnn.......nnnn.......kkk..kkkk......",
    "..ffff........rrrr..........aa......aaa.......nnn.......nnnn.......kkkk..kkkk.....",
    "..ffff........rrrr.........aaa......aaa.......nnn.......nnnn.......kkkk...kkkk....",
    "..fff..........rr..........aaa.....aaaa.......nnn........nnn........kk.....kkkk...",
    "fffffffff...rrrrrrrrr.......aaaaaaa.aaaaaa.nnnnnnnnn..nnnnnnnn...kkkkkkk..k.kkkkkk",
];

const SEXT6_ITALIC: [&str; 27] = [
    "..................fffff....................................................kkkkkk.....",
    "................ff....ff......................................................kk......",
    "...............f.....fff.....................................................kk.......",
    "..............ff.............................................................kk.......",
    ".............ff.............................................................kk........",
    "............fff.............................................................kk........",
    "............ff.............................................................kkk........",
    ".........f..ff..f....rrrr...rr...........aaa..a.......nnnn....n............kk......k..",
    ".........ffffffff....r.rr.rr..r........aa...aaaa.....nn.nn.nnn.nn.........kkk...kkkkk.",
    "...........ff..........rrr...rrr.....aa......aa........nn.n.....nn........kk...k..kk..",
    "...........ff.........rrr.....r.....aa......aaa........nnn.....nn........kkk..k.......",
    "..........ff..........rr...........aa.......aa........nnn......nn........kk.kk........",
    "..........ff.........rrr..........aaa.......aa........nn......nn........kkk..kk.......",
    "..........ff.........rr..........aaa.......aa........nnn......nn........kk....kk......",
    ".........ff..........rr..........aaa.......aa........nn......nn.........kk....kk......",
    ".........ff.........rr...........aa......aaa.........nn......nn........kk.....kk......",
    "........fff.........rr...........aa.....a.aa...a....nn......nnn...n....kk.....kkk..kk.",
    "........ff.........rr.............aa..aa..aa.aa....nnn.......nn.nn....kk.......kkkk...",
    "........ff..........................aa.....aa.................nn................k.....",
    ".......ff.............................................................................",
    ".......ff.............................................................................",
    ".f....ff..............................................................................",
    "ff...ff...............................................................................",
    ".ffff.................................................................................",
    "......................................................................................",
    "......................................................................................",
    "......................................................................................",
];

pub(crate) const SEXT9_ROMAN: [&str; 27] = [
    "..........ffffffff..............................................................................kkkkkkkkk.................",
    "........ff......fff.................................................................................kkkkk.................",
    ".......ff.......ffff...............................................................................kkkkkk.................",
    "......fff......fffff...............................................................................kkkkkk.................",
    ".....ffff.......fff................................................................................kkkkkk.................",
    ".....ffff..........................................................................................kkkkkk.................",
    "....fffff..........................................................................................kkkkkk.................",
    "....fffff..........................................................................................kkkkkk.................",
    "....fffff..........................................................................................kkkkkk.................",
    "....fffff..........................................................................................kkkkkk.................",
    "....fffff......................rr..............aaaaa..........................nnnn.................kkkkkk.................",
    "fffffffffffffff...rrrrrrrr...rr.rrrr........aaa.....aaa.........nnnnnnnnn...nn....nnnn.............kkkkkk......kk.kkkkk...",
    "....fffff.............rrrr..r....rrrr.....aaaa.......aaa............nnnnn.nn........nnn............kkkkkk........k........",
    "....fffff............rrrrr.r.....rrrrr....aaaa.......aaaa...........nnnn.n..........nnnn...........kkkkkk......kk.........",
    "....fffff............rrrrrr.....rrrrr....aaaaa.......aaaa...........nnnnnn..........nnnn...........kkkkkk.....k...........",
    "....fffff............rrrrrr......rrr......aaaa.......aaaa...........nnnnn...........nnnnn..........kkkkkk...kk............",
    "....fffff............rrrrr.................a.........aaaaa..........nnnnn...........nnnnn..........kkkkk...k..............",
    "....fffff............rrrrr..........................aaaaaa..........nnnn............nnnnn..........kkkkk.kkkk.............",
    "....fffff............rrrrr........................aa.aaaaa..........nnnn............nnnnn..........kkkkkkkkkkk............",
    "....fffff............rrrrrr...................aaaa...aaaaa..........nnnnn...........nnnnn..........kkkkk..kkkkk...........",
    "....fffff............rrrrrr................aaa.......aaaaa..........nnnnn...........nnnnn..........kkkkkk..kkkkkk.........",
    "....fffff............rrrrrr..............aaaa........aaaaa..........nnnnn...........nnnnn..........kkkkkk...kkkkkk........",
    "....fffff............rrrrrr.............aaaaa........aaaaa..........nnnnn...........nnnnn..........kkkkkk....kkkkkk.......",
    "....fffff............rrrrrr.............aaaa.........aaaa...........nnnnn...........nnnnn..........kkkkkk.....kkkkkk......",
    "....fffff............rrrrrr.............aaaa.........aaaa...........nnnnn...........nnnnn..........kkkkkk......kkkkkk.....",
    "....fffff.............rrrr..............aaaaa.......a.aaa...........nnnn............nnnnn...........kkkk........kkkkkk....",
    "fffffffffffff.....rrrrrrrrrrrrr...........aaaaaaaaaa..aaaaaaaa..nnnnnnnnnnnnn...nnnnnnnnnnnnn...kkkkkkkkkkk...kkkkkkkkkkkk",
];

const SEXT9_ITALIC: [&str; 39] = [
    "...........................fffffff............................................................................kkkkkkkk......",
    ".........................ff......ff...............................................................................kkk.......",
    "........................ff......ffff..............................................................................kkk.......",
    "......................fff......ffff..............................................................................kkk........",
    ".....................fff.........f...............................................................................kkk........",
    "....................fff.........................................................................................kkk.........",
    "....................fff.........................................................................................kkk.........",
    "...................fff.........................................................................................kkk..........",
    "...................fff.........................................................................................kkk..........",
    "..................fff.........................................................................................kkk...........",
    "..................fff.........................................................................................kkk...........",
    ".............fff.ffff.ffff.....rrrrrr.....rr................aaaaa...aa........nnnnnn......nnn................kkkk.......kkk.",
    ".............fff.fff.fffff....rrrrrrrr..rr..rr............aa.....a.aaaa......nnnnnnnn...nn...nn..............kkk......kkkkkk",
    ".................fff..............rrr.rr....rrr.........aa........aaaa...........nnn..nn.....nnn............kkkk.....k...kkk",
    "................ffff.............rrrrr....rrrrr.......aaa.........aaa............nnn.n.......nnnn...........kkk.....k....kkk",
    "................fff..............rrrr......rrr.......aaa.........aaaa...........nnnnn........nnn...........kkkk....k........",
    "................fff.............rrrr................aaa..........aaa............nnnn........nnnn...........kkk...kk.........",
    "...............ffff.............rrrr...............aaa..........aaaa...........nnnn.........nnn...........kkkkkkkk..........",
    "...............fff..............rrr...............aaa...........aaa............nnn.........nnnn...........kkk....kkk........",
    "...............fff.............rrr...............aaaa..........aaaa...........nnnn.........nnn...........kkkk....kkkk.......",
    "..............ffff.............rrr...............aaa...........aaa............nnn.........nnnn...........kkk......kkk.......",
    "..............fff.............rrr...............aaaa..........aaaa...........nnnn.........nnn...........kkkk......kkk.......",
    ".............ffff.............rrr...............aaaa..........aaa............nnn.........nnnn...........kkk.......kkk.......",
    ".............fff.............rrrr...............aaa..........aaaa............nnn.........nnn............kkk.......kkkk.....k",
    ".............fff.............rrr................aaa........aaaaaa....aa.....nnn.........nnnn.....n.....kkk.........kkk.....k",
    "............ffff............rrrr.................aaa......a..aaa....a.......nnn.........nnnn....n......kkk.........kkk....k.",
    "............fff............rrrr...................aa...aaa....aaa.aa.......nnn...........nnn..nn......kkk...........kkk.kk..",
    "............fff.....................................aaa.........aa.........................nnn........................kk....",
    "...........fff..............................................................................................................",
    "...........fff..............................................................................................................",
    "..........fff...............................................................................................................",
    "..........ff................................................................................................................",
    ".ff......ff.................................................................................................................",
    "ffff....ff..................................................................................................................",
    "fff....ff...................................................................................................................",
    ".ffffff.....................................................................................................................",
    "............................................................................................................................",
    "............................................................................................................................",
    "............................................................................................................................",
];

/// The serif cut resting in `letters`, roman then italic, read from the frame: only the serif letters
/// draw sextant glyphs. `None` when the letters are block ones, or when some of their rows are
/// scrolled out of `letters`, where the bitmap would not line up with the rows left.
pub(super) fn serif_cut(
    buf: &Buffer,
    letters: Rect,
) -> Option<(&'static [&'static str], &'static [&'static str])> {
    let sextant = (letters.top()..letters.bottom())
        .flat_map(|y| (letters.left()..letters.right()).map(move |x| (x, y)))
        .any(|p| buf[p].symbol().starts_with(|c: char| ('\u{1FB00}'..='\u{1FB3B}').contains(&c)));
    let (roman, italic): (&'static [&'static str], &'static [&'static str]) =
        if usize::from(letters.width) * 2 >= SEXT9_ROMAN[0].len() {
            (&SEXT9_ROMAN, &SEXT9_ITALIC)
        } else {
            (&SEXT6_ROMAN, &SEXT6_ITALIC)
        };
    (sextant && usize::from(letters.height) * 3 == roman.len()).then_some((roman, italic))
}

fn letter_index(b: u8) -> Option<usize> {
    match b {
        b'f' => Some(0),
        b'r' => Some(1),
        b'a' => Some(2),
        b'n' => Some(3),
        b'k' => Some(4),
        _ => None,
    }
}

/// The lit pixels of a bitmap in reading order, as `(x, y)` in pixels and the letter index.
pub(super) fn lit<'a>(bitmap: &'a [&'a str]) -> impl Iterator<Item = (usize, usize, usize)> + 'a {
    bitmap.iter().enumerate().flat_map(|(y, row)| {
        row.bytes()
            .enumerate()
            .filter_map(move |(x, b)| letter_index(b).map(|l| (x, y, l)))
    })
}

/// Leftmost and rightmost lit pixel column of each letter.
pub(super) fn letter_extents(bitmap: &[&str]) -> [(usize, usize); LETTERS] {
    let mut ext = [(usize::MAX, 0); LETTERS];
    for (x, _, l) in lit(bitmap) {
        ext[l].0 = ext[l].0.min(x);
        ext[l].1 = ext[l].1.max(x);
    }
    ext
}

/// A pixel canvas over a block of terminal cells; each 2x3 pixel cell blits as one [`SEXTANTS`]
/// glyph in the colour most of its lit pixels carry.
pub(super) struct Canvas {
    w: usize,
    h: usize,
    px: Vec<Option<Color>>,
}

impl Canvas {
    /// A blank canvas the size of `letters`. A pixel set outside it is dropped, so an effect never
    /// paints over the rows under the letters.
    pub(super) fn over(letters: Rect) -> Self {
        let (w, h) = (usize::from(letters.width) * 2, usize::from(letters.height) * 3);
        Self {
            w,
            h,
            px: vec![None; w * h],
        }
    }

    pub(super) fn set(&mut self, x: i32, y: i32, colour: Color) {
        if x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x < self.w && y < self.h {
            self.px[y * self.w + x] = Some(colour);
        }
    }

    /// Writes the canvas's cells into `buf` at `(x0, y0)`; a cell with no lit pixel becomes blank.
    pub(super) fn blit(&self, buf: &mut Buffer, x0: u16, y0: u16) {
        for cy in 0..self.h / 3 {
            for cx in 0..self.w / 2 {
                let mut bits = 0usize;
                let mut colours: Vec<(Color, u8)> = Vec::new();
                for dy in 0..3 {
                    for dx in 0..2 {
                        if let Some(colour) = self.px[(cy * 3 + dy) * self.w + cx * 2 + dx] {
                            bits |= 1 << (dy * 2 + dx);
                            match colours.iter_mut().find(|(k, _)| *k == colour) {
                                Some((_, n)) => *n += 1,
                                None => colours.push((colour, 1)),
                            }
                        }
                    }
                }
                let Some(c) = cell(buf, x0 + cx as u16, y0 + cy as u16) else {
                    continue;
                };
                c.set_char(SEXTANTS[bits]);
                if let Some(&(colour, _)) = colours.iter().max_by_key(|(_, n)| *n) {
                    c.fg = colour;
                }
            }
        }
    }
}

/// S1 on the serif letters: each letter is typed whole at its strike, inking from glow to the mark.
/// The cursor collapses into the rule row, which then draws out to both ends of the area.
fn paint_serif_type(buf: &mut Buffer, area: Rect, roman: &[&str], splash: Color, mark: Color, t: f32) {
    let glow = mark.lerp(&WARM, GLOW_MIX);
    let letters = letter_area(area);
    let mut cv = Canvas::over(letters);
    for (x, y, l) in lit(roman) {
        let appear = (l as f32 + 1.0) * TYPE_STRIKE_MS;
        if t >= appear {
            let ink = glow.lerp(&mark, ((t - appear) / TYPE_INK_MS).clamp(0.0, 1.0));
            cv.set(x as i32, y as i32, ink);
        }
    }
    let typed = ((t / TYPE_STRIKE_MS).floor() as usize).min(LETTERS);
    let ext = letter_extents(roman);
    let cursor_cell = if typed == 0 {
        0
    } else {
        // One pixel gap plus a 2-pixel notch after the letter's last pixel, as the switcher places it.
        (ext[typed - 1].1 + 1 + 2) / 2
    };
    let collapse_at = LETTERS as f32 * TYPE_STRIKE_MS + TYPE_HOLD_MS;
    let extend_at = collapse_at + TYPE_COLLAPSE_MS;
    let asc = roman.len() as f32;
    if t < extend_at {
        let height = if t < collapse_at {
            asc
        } else {
            (1.0 - Interpolation::QuadIn.alpha((t - collapse_at) / TYPE_COLLAPSE_MS)) * asc
        };
        let height = height.round() as usize;
        let x0 = cursor_cell * 2;
        for y in 0..height {
            for x in x0..x0 + CURSOR_W as usize * 2 {
                cv.set(x as i32, y as i32, glow);
            }
        }
        cv.blit(buf, area.x, letters.y);
        for x in area.left()..area.right() {
            if let Some(c) = cell(buf, x, area.y) {
                c.set_symbol(" ");
            }
        }
        if height == 0 {
            for dx in 0..CURSOR_W {
                if let Some(c) = cell(buf, area.x + cursor_cell as u16 + dx, area.y) {
                    c.set_symbol("─");
                    c.fg = glow;
                }
            }
        }
    } else {
        cv.blit(buf, area.x, letters.y);
        let e = Interpolation::QuartOut.alpha(((t - extend_at) / TYPE_EXTEND_MS).min(1.0));
        let colour = glow.lerp(&splash, ((t - extend_at) / TYPE_COOL_MS).clamp(0.0, 1.0));
        let centre = area.x as f32 + cursor_cell as f32 + CURSOR_W as f32 / 2.0;
        let left = centre - (centre - area.left() as f32) * e;
        let right = centre + (area.right() as f32 - centre) * e;
        for x in area.left()..area.right() {
            if let Some(c) = cell(buf, x, area.y) {
                let xf = x as f32 + 0.5;
                if xf >= left && xf <= right {
                    c.set_symbol("─");
                    c.fg = colour;
                } else {
                    c.set_symbol(" ");
                }
            }
        }
    }
}
