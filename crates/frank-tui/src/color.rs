//! Terminal colour capability and the xterm-256 palette.
//!
//! The chat paints with palette indices, and a few surfaces ask for 24-bit colours (theme hex
//! colours, the startup wordmark). A terminal that does not advertise true colour draws a
//! `38;2;r;g;b` escape as the wrong colour, so the output backend rewrites each `Color::Rgb` to
//! the nearest xterm-256 index there instead.

use std::sync::OnceLock;

use ratatui::style::Color;

const STANDARD: [[u8; 3]; 16] = [
    [0, 0, 0],
    [128, 0, 0],
    [0, 128, 0],
    [128, 128, 0],
    [0, 0, 128],
    [128, 0, 128],
    [0, 128, 128],
    [192, 192, 192],
    [128, 128, 128],
    [255, 0, 0],
    [0, 255, 0],
    [255, 255, 0],
    [0, 0, 255],
    [255, 0, 255],
    [0, 255, 255],
    [255, 255, 255],
];

const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// The standard xterm red, green and blue of a palette index.
pub fn rgb(index: u8) -> [u8; 3] {
    match index {
        0..=15 => STANDARD[usize::from(index)],
        16..=231 => {
            let n = usize::from(index - 16);
            [CUBE[n / 36], CUBE[n / 6 % 6], CUBE[n % 6]]
        }
        232..=255 => {
            let level = 8 + 10 * (index - 232);
            [level, level, level]
        }
    }
}

/// The palette index nearest `colour`, never one of the 16 the terminal's own theme defines.
pub fn nearest(colour: [u8; 3]) -> u8 {
    let distance = |candidate: [u8; 3]| -> i32 {
        candidate
            .iter()
            .zip(colour)
            .map(|(a, b)| (i32::from(*a) - i32::from(b)).pow(2))
            .sum()
    };
    (16..=255u8)
        .min_by_key(|&index| distance(rgb(index)))
        .unwrap_or(16)
}

/// Whether this terminal advertises 24-bit colour: `COLORTERM` is `truecolor` or `24bit`, or
/// `TERM` names a truecolour or direct-colour terminal. Read once, from the environment the
/// process started with.
pub fn truecolor() -> bool {
    static CAP: OnceLock<bool> = OnceLock::new();
    *CAP.get_or_init(|| {
        let colour_term = std::env::var("COLORTERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(colour_term.as_str(), "truecolor" | "24bit") {
            return true;
        }
        let term = std::env::var("TERM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        term.contains("truecolor")
            || term.contains("24bit")
            || term.contains("direct")
            || term.contains("kitty")
    })
}

/// `colour` as a terminal that does not show 24-bit colour draws it: a `Color::Rgb` becomes the
/// nearest palette index, every other colour stays as it is.
pub fn palette_colour(colour: Color) -> Color {
    match colour {
        Color::Rgb(r, g, b) => Color::Indexed(nearest([r, g, b])),
        other => other,
    }
}
