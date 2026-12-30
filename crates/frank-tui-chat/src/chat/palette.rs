//! Mixing two 256-colour palette indices, and the terminal colour a theme's hex colour draws with. The
//! chat paints with palette indices, so a blend of two of them lands on the nearest index (the standard
//! xterm values) instead of a 24-bit colour.

use frank_chat_look::ThemeColour;
use frank_tui::color::nearest;
use frank_tui::mermaid::ansi::ColorMode;
use ratatui::style::Color;

pub use frank_tui::color::rgb;

/// `base` moved `percent` of the way to `target`. `0` is `base`, `100` or more is `target`.
pub fn mix(base: u8, target: u8, percent: u8) -> u8 {
    if percent == 0 {
        return base;
    }
    if percent >= 100 || base == target {
        return target;
    }
    let weight = i32::from(percent);
    let (from, to) = (rgb(base), rgb(target));
    let mixed = [0, 1, 2].map(|c| {
        let value = (i32::from(from[c]) * (100 - weight) + i32::from(to[c]) * weight + 50) / 100;
        u8::try_from(value).unwrap_or(u8::MAX)
    });
    nearest(mixed)
}

/// The terminal colour a panel colour draws with. An index is `Color::Indexed`, `default` is the
/// terminal's own colour, and a hex colour is `Color::Rgb` on a terminal that shows 24-bit colour and
/// the nearest palette index on any other terminal.
pub fn terminal_colour(colour: ThemeColour, mode: ColorMode) -> Color {
    match colour {
        ThemeColour::Index(index) => Color::Indexed(index),
        ThemeColour::Default => Color::Reset,
        ThemeColour::Rgb(r, g, b) if mode == ColorMode::Truecolor => Color::Rgb(r, g, b),
        ThemeColour::Rgb(r, g, b) => Color::Indexed(nearest([r, g, b])),
    }
}

