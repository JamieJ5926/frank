use frank_tui::utils::visible_width;
use unicode_segmentation::UnicodeSegmentation;

/// Splits one logical line into chunks no wider than `text_w` columns, each with the byte offset it
/// starts at. Never empty: a blank line is one empty chunk. A row breaks after the last space that
/// fits, so a word moves whole to the next row; a word wider than the row, or text with no space
/// such as CJK, breaks at the column. It measures and breaks by grapheme, as `visible_width` does,
/// so a joined emoji is never split. A chunk always takes at least one grapheme, so a glyph wider
/// than the column still makes progress.
pub(super) fn wrap_line(line: &str, text_w: usize) -> Vec<(usize, &str)> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut width = 0;
    let mut after_space = None;
    for (i, grapheme) in line.grapheme_indices(true) {
        let w = visible_width(grapheme);
        // Twice at most: a wide glyph may not fit beside the word the first break carried down.
        while i > start && width + w > text_w {
            let cut = after_space.filter(|&at| at > start && at <= i).unwrap_or(i);
            rows.push((start, &line[start..cut]));
            start = cut;
            width = visible_width(&line[cut..i]);
            after_space = None;
        }
        width += w;
        if grapheme.starts_with(char::is_whitespace) {
            after_space = Some(i + grapheme.len());
        }
    }
    rows.push((start, &line[start..]));
    rows
}
