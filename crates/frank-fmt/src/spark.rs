//! Text charts for the CLI and the side panel: a sparkline of block glyphs, a share bar of full and
//! lowest blocks, and an SGR paint that colours a word only when the caller says the output is a
//! terminal.

/// The eight block glyphs, U+2581 (one eighth) to U+2588 (full block), lowest first.
const SPARK: [char; 8] = [
    '\u{2581}', '\u{2582}', '\u{2583}', '\u{2584}', '\u{2585}', '\u{2586}', '\u{2587}', '\u{2588}',
];

/// One glyph per value, each value scaled to 0..7 by the series maximum. A zero maximum maps every
/// value to the lowest glyph; empty input is an empty string.
pub fn sparkline(values: &[u64]) -> String {
    let max = values.iter().copied().max().unwrap_or(0);
    values
        .iter()
        .map(|&value| {
            let level = (u128::from(value) * 7)
                .checked_div(u128::from(max))
                .unwrap_or(0);
            SPARK[level as usize]
        })
        .collect()
}

const FULL: &str = "\u{2588}";
const LOWEST: &str = "\u{2581}";

/// `width` cells sharing out the total of `counts`: each count fills its proportional share of the
/// cells in order with the full block, and any cells left over take the lowest block. Width 0 or
/// all-zero counts give an empty string.
pub fn share_bar(counts: &[u64], width: usize) -> String {
    let total: u128 = counts.iter().map(|&count| u128::from(count)).sum();
    if width == 0 || total == 0 {
        return String::new();
    }
    let mut bar = String::new();
    let mut filled = 0;
    for &count in counts {
        let cells = (u128::from(count) * width as u128 / total) as usize;
        bar.push_str(&FULL.repeat(cells));
        filled += cells;
    }
    bar.push_str(&LOWEST.repeat(width - filled));
    bar
}

/// `text` wrapped in the SGR `sgr` and a reset when `colour` is true and `sgr` is not empty;
/// otherwise `text` as it is.
pub fn paint(text: &str, sgr: &str, colour: bool) -> String {
    if colour && !sgr.is_empty() {
        format!("\u{1b}[{sgr}m{text}\u{1b}[0m")
    } else {
        text.to_owned()
    }
}
