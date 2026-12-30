//! The startup-wordmark morph effects: a pixel morph between the italic and roman cuts, and a
//! hairline-to-stroke sketch. Each paints over the resting wordmark for its preset's length and
//! ends on the plain wordmark. Block letters have neither an italic nor hairlines, so on them both
//! play the glow sweep.

use super::startup_effects::{
    Canvas, GLOW_MIX, GLOW_SWEEP_MS, LETTERS, WARM, letter_area, letter_extents, lit, mark_colour,
    paint_glowsweep, serif_cut,
};
use super::*;
use tachyonfx::Interpolatable;

/// S2 morph timings, in ms: a splash-coloured ghost of the other style holds, then each letter's
/// pixels travel to the resting style and ink to the mark.
const MORPH_HOLD_MS: f32 = 80.0;
const MORPH_STAGGER_MS: f32 = 70.0;
const MORPH_TRAVEL_MS: f32 = 360.0;
const MORPH_INK_MS: f32 = 160.0;
/// S3 hairline-to-stroke timings, in ms: the hairlines sketch in splash, then each letter's thick
/// strokes press in from the baseline in glow and ink to the mark; its thick strokes ink over
/// [`HAIR_THICK_INK_MS`] and its hairlines over [`HAIR_INK_MS`].
const HAIR_SKETCH_MS: f32 = 300.0;
const HAIR_PRESS_MS: f32 = 180.0;
const HAIR_STAGGER_MS: f32 = 70.0;
const HAIR_FILL_MS: f32 = 120.0;
const HAIR_THICK_INK_MS: f32 = 220.0;
const HAIR_INK_MS: f32 = 340.0;

/// The morph: a splash-coloured ghost of the other style holds, then letter by letter each pixel
/// travels to its place in the resting style, brightening to glow in flight, and inks to the mark
/// as it lands. Pixels pair up in reading order inside each letter, so rows slide sideways.
pub(super) fn morph(splash: Color, duration: Duration, easing: Interpolation) -> Effect {
    fx::effect_fn_buf((), EffectTimer::new(duration, easing), move |_, ctx, buf| {
        if ctx.timer.done() {
            return;
        }
        let alpha = ctx.timer.alpha().clamp(0.0, 1.0);
        let letters = letter_area(ctx.area);
        if let Some(mark) = mark_colour(buf, letters) {
            let Some((roman, italic)) = serif_cut(buf, letters) else {
                return paint_glowsweep(buf, ctx.area, splash, mark, alpha * GLOW_SWEEP_MS);
            };
            let total = MORPH_HOLD_MS
                + (LETTERS as f32 - 1.0) * MORPH_STAGGER_MS
                + MORPH_TRAVEL_MS
                + MORPH_INK_MS;
            paint_morph(buf, letters, (roman, italic), splash, mark, alpha * total);
        }
    })
}

/// The hairline-to-stroke: hairlines and serifs sketch in left to right in splash; letter by letter
/// the thick strokes press in from the baseline up in glow, and each letter inks to the mark.
pub(super) fn hairline(splash: Color, duration: Duration, easing: Interpolation) -> Effect {
    fx::effect_fn_buf((), EffectTimer::new(duration, easing), move |_, ctx, buf| {
        if ctx.timer.done() {
            return;
        }
        let alpha = ctx.timer.alpha().clamp(0.0, 1.0);
        let letters = letter_area(ctx.area);
        if let Some(mark) = mark_colour(buf, letters) {
            let Some((roman, _)) = serif_cut(buf, letters) else {
                return paint_glowsweep(buf, ctx.area, splash, mark, alpha * GLOW_SWEEP_MS);
            };
            let total = HAIR_PRESS_MS
                + (LETTERS as f32 - 1.0) * HAIR_STAGGER_MS
                + HAIR_FILL_MS
                + HAIR_INK_MS;
            paint_hairline(buf, letters, roman, splash, mark, alpha * total);
        }
    })
}

fn bitmap_on(bitmap: &[&str], x: usize, y: usize) -> bool {
    bitmap
        .get(y)
        .and_then(|row| row.as_bytes().get(x))
        .is_some_and(|&b| b != b'.')
}

/// Length of the horizontal run of lit pixels through `(x, y)`.
fn run_h(bitmap: &[&str], x: usize, y: usize) -> usize {
    let left = (0..x).rev().take_while(|&i| bitmap_on(bitmap, i, y)).count();
    let right = (x + 1..bitmap[0].len())
        .take_while(|&i| bitmap_on(bitmap, i, y))
        .count();
    left + 1 + right
}

/// Length of the vertical run of lit pixels through `(x, y)`.
fn run_v(bitmap: &[&str], x: usize, y: usize) -> usize {
    let up = (0..y).rev().take_while(|&j| bitmap_on(bitmap, x, j)).count();
    let down = (y + 1..bitmap.len())
        .take_while(|&j| bitmap_on(bitmap, x, j))
        .count();
    up + 1 + down
}

/// S2: a splash-coloured ghost of the other style holds; letter by letter each pixel travels to its
/// place in the resting roman, brightening to glow in flight, and inks to the mark as it lands. The
/// italic `f` hangs below the roman's baseline; the canvas cuts it there.
fn paint_morph(
    buf: &mut Buffer,
    letters: Rect,
    (roman, italic): (&[&str], &[&str]),
    splash: Color,
    mark: Color,
    t: f32,
) {
    let glow = mark.lerp(&WARM, GLOW_MIX);
    let mut cv = Canvas::over(letters);
    // The italic is centred on the roman, so a wider italic starts left of the roman's origin by
    // half the difference in cells (the switcher anchors both at the same pixel column when the
    // difference is odd).
    let dx = (roman[0].len() as i32 - italic[0].len() as i32) / 4 * 2;
    for l in 0..LETTERS {
        let a: Vec<(i32, i32)> = lit(italic)
            .filter(|&(_, _, k)| k == l)
            .map(|(x, y, _)| (x as i32 + dx, y as i32))
            .collect();
        let b: Vec<(i32, i32)> = lit(roman)
            .filter(|&(_, _, k)| k == l)
            .map(|(x, y, _)| (x as i32, y as i32))
            .collect();
        if a.is_empty() || b.is_empty() {
            continue;
        }
        let start = MORPH_HOLD_MS + l as f32 * MORPH_STAGGER_MS;
        let p = ((t - start) / MORPH_TRAVEL_MS).clamp(0.0, 1.0);
        let e = Interpolation::CubicInOut.alpha(p);
        let colour = if p < 1.0 {
            splash.lerp(&glow, p)
        } else {
            glow.lerp(&mark, ((t - start - MORPH_TRAVEL_MS) / MORPH_INK_MS).clamp(0.0, 1.0))
        };
        let n = a.len().max(b.len());
        for k in 0..n {
            let (sx, sy) = a[k * a.len() / n];
            let (tx, ty) = b[k * b.len() / n];
            let x = (sx as f32 + (tx - sx) as f32 * e).round() as i32;
            let y = (sy as f32 + (ty - sy) as f32 * e).round() as i32;
            cv.set(x, y, colour);
        }
    }
    cv.blit(buf, letters.x, letters.y);
}

/// S3: hairlines and serifs sketch in left to right in splash; letter by letter the thick strokes
/// press in from the baseline up in glow, then each letter inks to the mark.
fn paint_hairline(
    buf: &mut Buffer,
    letters: Rect,
    roman: &[&str],
    splash: Color,
    mark: Color,
    t: f32,
) {
    let glow = mark.lerp(&WARM, GLOW_MIX);
    let mut cv = Canvas::over(letters);
    let ext = letter_extents(roman);
    let wx0 = ext[0].0 as f32;
    let wx1 = ext[LETTERS - 1].1 as f32;
    let asc = roman.len() as f32;
    for (x, y, l) in lit(roman) {
        let press = HAIR_PRESS_MS + l as f32 * HAIR_STAGGER_MS;
        let thick = run_h(roman, x, y) >= 2 && run_v(roman, x, y) >= 2;
        let colour = if thick {
            let up = ((asc - 1.0 - y as f32) / asc).max(0.0);
            let reveal = press + HAIR_FILL_MS * up;
            if t < reveal {
                continue;
            }
            glow.lerp(&mark, ((t - reveal) / HAIR_THICK_INK_MS).clamp(0.0, 1.0))
        } else {
            let reveal = HAIR_SKETCH_MS * (x as f32 - wx0) / (wx1 - wx0).max(1.0);
            if t < reveal {
                continue;
            }
            splash.lerp(&mark, ((t - press) / (HAIR_FILL_MS + HAIR_INK_MS)).clamp(0.0, 1.0))
        };
        cv.set(x as i32, y as i32, colour);
    }
    cv.blit(buf, letters.x, letters.y);
}
