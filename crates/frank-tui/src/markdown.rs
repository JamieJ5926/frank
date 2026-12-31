//! Block and inline markdown parsing for assistant transcript text. Produces plain data;
//! painting is the caller's job.

use std::sync::Arc;

/// Emphasis and code state shared by a run of text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub link: bool,
    pub link_url: bool,
}

impl InlineStyle {
    /// Unstyled text.
    pub const fn plain() -> Self {
        Self {
            bold: false,
            italic: false,
            strike: false,
            code: false,
            link: false,
            link_url: false,
        }
    }
}

/// A run of text that shares one style and one link target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: InlineStyle,
    /// Where a `link` span points: the target of `[text](url)`, a bare URL's own text, or
    /// `mailto:` and an address.
    pub url: Option<Arc<str>>,
}

/// The marker that opens a list item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    Bullet,
    /// The number as written in the source, and the `.` or `)` after it.
    Number(u64, char),
    /// A `- [ ]` or `- [x]` item.
    Task {
        done: bool,
    },
}

/// Column alignment from the delimiter row's colons. No colon is Left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// One line of a block quote: how many `>` markers opened it, and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteLine {
    pub depth: usize,
    /// The indent level and marker of a line that opens a list item, which `spans` leaves out.
    pub item: Option<(usize, Marker)>,
    /// The level of a heading line, whose `#` marks `spans` leaves out.
    pub heading: Option<u8>,
    pub spans: Vec<Span>,
}

/// One block of transcript text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// One blank source line.
    Blank,
    Heading {
        level: u8,
        spans: Vec<Span>,
        /// The indent level of the list item the heading is in.
        item: Option<usize>,
    },
    Rule,
    /// Each source line is its own row; hard breaks are kept.
    Paragraph {
        lines: Vec<Vec<Span>>,
        /// The indent level of the list item this paragraph belongs to, when it follows
        /// another block of that item, such as a sub-list or code.
        item: Option<usize>,
    },
    /// A list item: its marker line, then each indented line that continues its text. A later
    /// indented paragraph follows one empty line for each blank line above it.
    Item {
        indent: usize,
        marker: Marker,
        lines: Vec<Vec<Span>>,
    },
    /// One entry per source line, with every `>` marker consumed. A plain line with no marker
    /// under quoted paragraph text is an entry at the depth of the line above it. A fence opened
    /// in quote text is not held here: its lines are a `Code` block of their own.
    Quote {
        lines: Vec<QuoteLine>,
        /// The indent level of the list item the quote is in.
        item: Option<usize>,
    },
    /// Fenced code. Content lines are verbatim.
    Code {
        lang: Option<String>,
        lines: Vec<String>,
        /// The indent level of the list item the fence is in.
        item: Option<usize>,
    },
    /// A pipe table. Cells are source text. `aligns` and every row have one entry per header.
    Table {
        headers: Vec<String>,
        aligns: Vec<Align>,
        rows: Vec<Vec<String>>,
        /// The indent level of the list item the table's header is in.
        item: Option<usize>,
    },
}

/// The byte offset just after the last `\n`-ended line of `text[from..]` that leaves
/// `parse_blocks` with no open block, no open fence and no list item that a later line can add to:
/// a closing fence whose next line has started and is not indented, or outside a fence a
/// rule, or a blank line or top-level bullet item whose next line has started and is neither
/// blank nor indented, so cannot continue an item, or the indented line before a top-level
/// bullet. A heading is not one, because the painter spaces it by the block after it, and a
/// numbered or nested item is not one, because the painter pads a number to the widest in its
/// run. `from` must be such an offset itself (or 0), and the
/// result is `from` when no later line qualifies. `parse_blocks` of the text before that offset
/// (without its last `\n`) followed by `parse_blocks` of the text after it gives the blocks of
/// the whole text, which lets a streaming reply re-render only its tail. The rule follows the upstream Rust terminal UI's
/// `markdown_incremental.rs` `find_last_complete_block_checkpoint`, cut to this parser's blocks.
pub fn block_end(text: &str, from: usize) -> usize {
    let mut end = from;
    let mut fence: Option<(char, usize)> = None;
    let mut start = from;
    // Whether the lines above may be a quote, which a line with no mark can continue.
    let mut quoted = false;
    // The line before `line`. `from` follows a clean line, which is never a table header, so it starts empty.
    let mut previous = "";
    while let Some(len) = text[start..].find('\n') {
        let raw = &text[start..start + len];
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let next = start + len + 1;
        let clean = match fence {
            Some((ch, min)) => {
                let closed = is_closing_fence(line, ch, min);
                if closed {
                    fence = None;
                }
                // An indented line after the fence may belong to a list item that holds it.
                closed && text[next..].starts_with(|c: char| !c.is_whitespace())
            }
            None => {
                if let Some((ch, min, _)) = opening_fence(line) {
                    fence = Some((ch, min));
                    false
                } else if let Some((ch, min, _)) =
                    list_item(line).and_then(|(_, marker, rest)| item_fence(line, marker, rest))
                {
                    fence = Some((ch, min));
                    false
                } else {
                    // parse_blocks takes a line under a table header as that table's delimiter row before it
                    // looks for a bullet, so `- | -` after `a | b` is not a checkpoint.
                    let delimiter = has_pipe(previous) && delimiter_row(line).is_some();
                    let bullet = !delimiter
                        && list_item(line).is_some_and(|(indent, marker, _)| {
                            indent == 0 && !matches!(marker, Marker::Number(..))
                        });
                    // Such a bullet closes the indented line above it, so the split also goes before
                    // the bullet. A heading or quote stays with it: the painter spaces them by it.
                    if bullet
                        && previous.starts_with([' ', '\t'])
                        && heading(previous).is_none()
                        && !quoted
                    {
                        end = start;
                    }
                    is_rule(line)
                        || ((bullet || line.trim().is_empty())
                            && text[next..].starts_with(|c: char| !c.is_whitespace()))
                }
            }
        };
        if clean {
            end = next;
        }
        quoted = quote_text(line).is_some()
            || (quoted && !line.trim().is_empty() && list_item(line).is_none());
        previous = line;
        start = next;
    }
    end
}

/// Splits `text` on `\n` into blocks. An unclosed fence still yields its `Code` block, so a
/// streamed partial reply paints as code before the fence closes.
pub fn parse_blocks(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut open: Option<Block> = None;
    let mut para = Para::default();
    let mut fence: Option<Fence> = None;
    // The quote depth of the open table, read only while a table is open.
    let mut table_depth = 0;
    // A fence opened in quote text and not yet closed, with the quote depth it opened at.
    let mut quote_fence: Option<(usize, Fence)> = None;
    // Whether the last quote line is paragraph text, which a line with no `>` continues. Read
    // only while a quote is open.
    let mut quote_paragraph = false;
    // The list items a later line can still belong to, outermost first; their levels increase.
    let mut items: Vec<(usize, Marker)> = Vec::new();
    let mut source = text.split('\n').peekable();
    while let Some(raw) = source.next() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        // A fence in a quote takes its opening depth's markers off each line, so a deeper `>` is
        // the code's own text. A line with fewer markers ends the fence and is read as usual.
        if let Some((depth, mut f)) = quote_fence.take() {
            match quote_markers(line, depth) {
                Some((found, rest)) if found == depth => {
                    if is_closing_fence(rest, f.ch, f.len) {
                        blocks.push(f.into_block());
                    } else {
                        f.lines.push(strip_indent(rest, f.indent).to_string());
                        quote_fence = Some((depth, f));
                    }
                    continue;
                }
                _ => blocks.push(f.into_block()),
            }
        }
        if let Some(mut f) = fence.take() {
            if is_closing_fence(line, f.ch, f.len) {
                blocks.push(f.into_block());
            } else {
                f.lines.push(strip_indent(line, f.indent).to_string());
                fence = Some(f);
            }
            continue;
        }
        // A line ends every list item it is not indented past.
        if !line.trim().is_empty() {
            let level = count_indent(line);
            items.truncate(items.partition_point(|&(item, _)| item < level));
        }
        if let Some((ch, len, indent)) = opening_fence(line) {
            close(&mut blocks, &mut open, &mut para);
            fence = Some(Fence {
                ch,
                len,
                indent,
                lang: fence_info_lang(line, ch),
                lines: Vec::new(),
                item: items.last().map(|&(level, _)| level),
            });
            continue;
        }
        if line.trim().is_empty() {
            close(&mut blocks, &mut open, &mut para);
            blocks.push(Block::Blank);
            continue;
        }
        if is_rule(line) {
            close(&mut blocks, &mut open, &mut para);
            items.clear();
            blocks.push(Block::Rule);
            continue;
        }
        if let Some((level, rest)) = heading(line) {
            close(&mut blocks, &mut open, &mut para);
            blocks.push(Block::Heading {
                level,
                spans: parse_inline(rest),
                item: items.last().map(|&(level, _)| level),
            });
            continue;
        }
        if let Some((indent, marker, rest)) = list_item(line) {
            close(&mut blocks, &mut open, &mut para);
            items.push((indent, marker));
            if let Some((ch, len, column)) = item_fence(line, marker, rest) {
                // The item is its marker alone, and the fence opens under it.
                blocks.push(Block::Item {
                    indent,
                    marker,
                    lines: vec![Vec::new()],
                });
                fence = Some(Fence {
                    ch,
                    len,
                    indent: column,
                    lang: fence_info_lang(rest, ch),
                    lines: Vec::new(),
                    item: Some(indent),
                });
            } else {
                para.item = Some((indent, marker));
                para.lines.push(rest);
            }
            continue;
        }
        // A table reads the text after its `>` markers, at the quote depth of its header, so a
        // table in a quote draws as a table, and a quote line never joins a table outside it.
        let (cell_depth, cell_text) = table_text(line);
        if let Some(Block::Table { aligns, rows, .. }) = open.as_mut()
            && table_depth == cell_depth
            && has_pipe(cell_text)
        {
            let mut cells = split_cells(cell_text);
            cells.resize(aligns.len(), String::new());
            rows.push(cells);
            continue;
        }
        if let Some((next_depth, next_text)) = source
            .peek()
            .copied()
            .map(|next| table_text(next.strip_suffix('\r').unwrap_or(next)))
            && next_depth == cell_depth
            && let Some(aligns) = delimiter_row(next_text)
            && has_pipe(cell_text)
            && split_cells(cell_text).len() == aligns.len()
        {
            source.next();
            close(&mut blocks, &mut open, &mut para);
            table_depth = cell_depth;
            open = Some(Block::Table {
                headers: split_cells(cell_text),
                aligns,
                rows: Vec::new(),
                item: items.last().map(|&(level, _)| level),
            });
            continue;
        }
        if let Some((depth, rest)) = quote_text(line) {
            // The list item the quote is in.
            let owner = items.last().map(|&(level, _)| level);
            if let Some((ch, len, indent)) = opening_fence(rest) {
                close(&mut blocks, &mut open, &mut para);
                let lang = fence_info_lang(rest, ch);
                quote_fence = Some((depth, Fence::new(ch, len, indent, lang, owner)));
                continue;
            }
            let list = list_item(rest);
            // A quoted item that opens a fence is its marker alone, and the fence opens under it.
            let item_opens = list.and_then(|(_, marker, text)| {
                item_fence(rest, marker, text).map(|(ch, len, column)| {
                    Fence::new(ch, len, column, fence_info_lang(text, ch), owner)
                })
            });
            let (item, heading, text) = match list {
                Some((indent, marker, text)) => {
                    let text = if item_opens.is_some() { "" } else { text };
                    (Some((indent, marker)), None, text)
                }
                None => match heading(rest) {
                    Some((level, text)) => (None, Some(level), text),
                    None => (None, None, rest),
                },
            };
            quote_paragraph =
                item.is_none() && heading.is_none() && !is_rule(rest) && !rest.trim().is_empty();
            let quoted = QuoteLine {
                depth,
                item,
                heading,
                spans: parse_inline(text),
            };
            // A marked line that leaves the quote's list item, or enters one, starts a new quote.
            match open.as_mut() {
                Some(Block::Quote { lines, item }) if *item == owner => lines.push(quoted),
                _ => {
                    close(&mut blocks, &mut open, &mut para);
                    open = Some(Block::Quote {
                        lines: vec![quoted],
                        item: owner,
                    });
                }
            }
            if let Some(f) = item_opens {
                close(&mut blocks, &mut open, &mut para);
                quote_fence = Some((depth, f));
            }
            continue;
        }
        // A line with no mark under quoted paragraph text continues that paragraph. Blank
        // lines, rules, headings, list items and fences were taken above.
        if quote_paragraph
            && let Some(Block::Quote { lines, .. }) = open.as_mut()
            && let Some(depth) = lines.last().map(|last| last.depth)
        {
            lines.push(QuoteLine {
                depth,
                item: None,
                heading: None,
                spans: parse_inline(line.trim_start()),
            });
            continue;
        }
        // An indented line under a list item's text is more of that text.
        let in_item = para.item.is_some() || para.under.is_some();
        let continues = in_item && (line.starts_with("  ") || line.starts_with('\t'));
        if open.is_some() || (in_item && !continues) {
            close(&mut blocks, &mut open, &mut para);
        }
        if continues {
            // Such a line did not end its own item, however far it is indented.
            if let Some((level, marker)) = para.item.or(para.under)
                && items.last().is_none_or(|&(last, _)| last < level)
            {
                items.push((level, marker));
            }
            para.lines.push(line.trim_start());
            continue;
        }
        // A new paragraph indented past an open item is that item's: it joins the item block
        // when only blank lines lie between them, and else is a paragraph block under the item.
        if para.lines.is_empty()
            && let Some(&(level, marker)) = items.last()
        {
            if item_above(&blocks, level) {
                para.item = Some((level, marker));
                para.after_blank = true;
            } else {
                para.under = Some((level, marker));
            }
            para.lines.push(line.trim_start());
            continue;
        }
        para.lines.push(line);
    }
    if let Some(f) = fence.or(quote_fence.map(|(_, f)| f)) {
        blocks.push(f.into_block());
    }
    close(&mut blocks, &mut open, &mut para);
    blocks
}

/// A fence that is open and collecting code lines.
struct Fence {
    ch: char,
    len: usize,
    indent: usize,
    lang: Option<String>,
    lines: Vec<String>,
    /// The indent level of the list item the fence is in.
    item: Option<usize>,
}

impl Fence {
    /// A fence that has collected no line yet.
    fn new(ch: char, len: usize, indent: usize, lang: Option<String>, item: Option<usize>) -> Self {
        Self {
            ch,
            len,
            indent,
            lang,
            lines: Vec::new(),
            item,
        }
    }

    fn into_block(self) -> Block {
        Block::Code {
            lang: self.lang,
            lines: self.lines,
            item: self.item,
        }
    }
}

/// The source lines of the open paragraph or list item, parsed as one run when it closes.
#[derive(Default)]
struct Para<'a> {
    /// The indent level and marker when the lines are a list item's text.
    item: Option<(usize, Marker)>,
    lines: Vec<&'a str>,
    /// The lines are a later paragraph of the item above the blank blocks, and join it.
    after_blank: bool,
    /// The item the lines belong to as a paragraph block of their own.
    under: Option<(usize, Marker)>,
}

/// Whether `blocks` ends in blank lines under an item block at `level`.
fn item_above(blocks: &[Block], level: usize) -> bool {
    blocks.last() == Some(&Block::Blank)
        && matches!(
            blocks.iter().rev().find(|block| **block != Block::Blank),
            Some(Block::Item { indent, .. }) if *indent == level
        )
}

/// Ends the open block and the open paragraph or item, if any. Those lines are open only while
/// `open` is `None`, so the two never both hold a block.
fn close(blocks: &mut Vec<Block>, open: &mut Option<Block>, para: &mut Para<'_>) {
    if !para.lines.is_empty() {
        let lines = parse_paragraph(&para.lines);
        let under = para.under.take().map(|(level, _)| level);
        let item = para.item.take();
        if std::mem::take(&mut para.after_blank) {
            let mut blanks = 0;
            while blocks.pop_if(|block| *block == Block::Blank).is_some() {
                blanks += 1;
            }
            if let Some(Block::Item { lines: above, .. }) = blocks.last_mut() {
                above.extend(std::iter::repeat_n(Vec::new(), blanks));
                above.extend(lines);
            }
        } else {
            blocks.push(match item {
                Some((indent, marker)) => Block::Item {
                    indent,
                    marker,
                    lines,
                },
                None => Block::Paragraph { lines, item: under },
            });
        }
        para.lines.clear();
    }
    if let Some(block) = open.take() {
        blocks.push(block);
    }
}

fn has_pipe(line: &str) -> bool {
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '|' => return true,
            _ => {}
        }
    }
    false
}

/// The line without surrounding space and one outer pipe on each side. An escaped `\|` at the
/// end is cell content, not a border.
fn strip_border(line: &str) -> &str {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    match t.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => t,
    }
}

fn split_cells(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = strip_border(line).chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' => {
                cells.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn delimiter_row(line: &str) -> Option<Vec<Align>> {
    if !has_pipe(line) {
        return None;
    }
    let mut aligns = Vec::new();
    for cell in strip_border(line).split('|') {
        let cell = cell.trim();
        let body = cell.strip_prefix(':').unwrap_or(cell);
        let body = body.strip_suffix(':').unwrap_or(body);
        if body.is_empty() || !body.bytes().all(|b| b == b'-') {
            return None;
        }
        aligns.push(match (cell.starts_with(':'), cell.ends_with(':')) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        });
    }
    Some(aligns)
}

/// Parses one source line into styled spans. Bold and code that never close run to the end of
/// the line.
pub fn parse_inline(text: &str) -> Vec<Span> {
    parse_paragraph(&[text]).remove(0)
}

/// Parses a paragraph's source lines into one run of styled spans per line. Bold, italic, strike
/// and code carry across a soft break only when their closer is on a later line.
fn parse_paragraph(lines: &[&str]) -> Vec<Vec<Span>> {
    parse_rows(lines, false)
}

/// `parse_paragraph`, where `in_label` says `lines` is a link's label: an image there is its alt
/// text alone, as the link's url follows.
fn parse_rows(lines: &[&str], in_label: bool) -> Vec<Vec<Span>> {
    let chars: Vec<char> = lines.join("\n").chars().collect();
    let mut rows = Vec::with_capacity(lines.len());
    let mut spans = Vec::new();
    let (mut bold, mut strike, mut code) = (false, false, false);
    let mut italic: Option<char> = None;
    // Where the open `prose_pair` closes, and its marker's length.
    let mut pair: Option<(usize, usize)> = None;
    let line_end = |from: usize| {
        chars[from..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |n| from + n)
    };
    let mut end = line_end(0);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            rows.push(std::mem::take(&mut spans));
            i += 1;
            end = line_end(i);
            code = code && code_closes_later(&chars, i);
            // One `***` closes bold and italic together, which neither single search sees.
            let both = bold && italic == Some('*') && triple_closes_later(&chars, i, code);
            bold = bold && (both || bold_closes_later(&chars, i, code, italic == Some('*')));
            italic = italic.filter(|&mark| both || closes_later(&chars, i, mark, 1, code));
            strike = strike && closes_later(&chars, i, '~', 2, code);
            continue;
        }
        // Consume an escape as a pair, even when the backslash is part of the text.
        if !code
            && c == '\\'
            && let Some(&next) = chars.get(i + 1).filter(|next| next.is_ascii_punctuation())
        {
            let style = InlineStyle {
                bold,
                italic: italic.is_some(),
                strike,
                ..InlineStyle::plain()
            };
            if keeps_backslash(&chars[..end], i, next) {
                push_char(&mut spans, c, style);
            }
            push_char(&mut spans, next, style);
            i += 2;
            continue;
        }
        if let Some((close, len)) = pair
            && close == i
        {
            if len == 2 {
                bold = false;
            } else {
                italic = None;
            }
            pair = None;
            i += len;
            continue;
        }
        let style = InlineStyle {
            bold,
            italic: italic.is_some(),
            strike,
            code,
            link: false,
            link_url: false,
        };
        if c == '`' {
            code = !code;
            i += 1;
            continue;
        }
        if !code
            && pair.is_none()
            && italic.is_none()
            && let Some((close, len)) = prose_pair(&chars, i)
            && !(bold && len == 2)
        {
            if len == 2 {
                bold = true;
            } else {
                italic = Some(c);
            }
            pair = Some((close, len));
            i += len;
            continue;
        }
        if !code && let Some(after) = dunder_end(&chars, i) {
            let name: String = chars[i..after].iter().collect();
            push(&mut spans, &name, style, None);
            i = after;
            continue;
        }
        // `***both***` opens bold and italic together only when a `***` closes it, and a `***`
        // closes both however they opened.
        if !code && chars[i..].starts_with(&['*', '*', '*']) {
            if bold && italic == Some('*') && closes_triple(&chars, i) {
                bold = false;
                italic = None;
                pair = None;
                i += 3;
                continue;
            }
            if !bold
                && italic.is_none()
                && starts_word(&chars, i)
                && chars
                    .get(i + 3)
                    .is_some_and(|&n| !n.is_whitespace() && n != '*')
                && triple_closes_later(&chars, i + 3, false)
            {
                bold = true;
                italic = Some('*');
                i += 3;
                continue;
            }
        }
        if !code && c == '*' && chars.get(i + 1) == Some(&'*') {
            if bold && ends_word(&chars[i + 2..]) {
                bold = false;
            } else if !bold && opens_bold(&chars, i, italic == Some('*')) {
                bold = true;
            } else {
                push(&mut spans, "**", style, None);
            }
            i += 2;
            continue;
        }
        if !code && c == '~' && chars.get(i + 1) == Some(&'~') {
            if strike && ends_word(&chars[i + 2..]) {
                strike = false;
                i += 2;
                continue;
            }
            if !strike
                && starts_word(&chars, i)
                && (has_strike_closer(&chars[..end], i + 2)
                    || closes_later(&chars, i + 2, '~', 2, false))
            {
                strike = true;
                i += 2;
                continue;
            }
        }
        if !code && (c == '*' || (c == '_' && single_underscore(&chars, i))) {
            match italic {
                Some(open)
                    if open == c
                        && i > 0
                        && !chars[i - 1].is_whitespace()
                        && ends_word(&chars[i + 1..]) =>
                {
                    italic = None;
                    i += 1;
                    continue;
                }
                None if starts_word(&chars, i)
                    && chars.get(i + 1).is_some_and(|n| !n.is_whitespace())
                    && (has_italic_closer(&chars[..end], i, c)
                        || closes_later(&chars, i + 1, c, 1, false)) =>
                {
                    italic = Some(c);
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }
        // Where the `[` of a link, or of an image after its `!`, would be.
        let image = c == '!';
        let open = i + usize::from(image);
        if !code
            && chars.get(open) == Some(&'[')
            && let Some((label_end, url_end)) = link_at(&chars, open)
        {
            let label: String = chars[open + 1..label_end].iter().collect();
            let url: Arc<str> = link_target(&chars[label_end + 2..url_end]).into();
            // Only an image has an empty label: it shows its file name, taken as written.
            let label_spans = if label.is_empty() {
                let path = url.split(['?', '#', ' ']).next().unwrap_or_default();
                let name = path.trim_end_matches('/').rsplit('/').next();
                vec![Span {
                    text: name.unwrap_or_default().to_string(),
                    style: InlineStyle::plain(),
                    url: None,
                }]
            } else {
                parse_rows(&[&label], true).remove(0)
            };
            for label_span in label_spans {
                let s = label_span.style;
                push(
                    &mut spans,
                    &label_span.text,
                    InlineStyle {
                        link: true,
                        bold: style.bold || s.bold,
                        italic: style.italic || s.italic,
                        strike: style.strike || s.strike,
                        ..s
                    },
                    Some(&url),
                );
            }
            if !(image && in_label) {
                push(
                    &mut spans,
                    &format!(" ({url})"),
                    InlineStyle {
                        link_url: true,
                        ..InlineStyle::plain()
                    },
                    None,
                );
            }
            i = url_end + 1;
            continue;
        }
        if !code && let Some(mut end) = bare_url_end(&chars, i) {
            // A `**` ending the URL closes the bold around it, unless it ends a glob such as `/**`.
            if bold
                && chars[end - 2..end] == ['*', '*']
                && !matches!(chars[end - 3], '/' | '*')
                && ends_word(&chars[end..])
            {
                end = bare_url_end(&chars[..end - 2], i).unwrap_or(end - 2);
            }
            let url: Arc<str> = chars[i..end].iter().collect::<String>().into();
            push(
                &mut spans,
                &url,
                InlineStyle {
                    link: true,
                    ..style
                },
                Some(&url),
            );
            i = end;
            continue;
        }
        if !code && let Some(end) = email_end(&chars, i) {
            let address: String = chars[i..end].iter().collect();
            let url: Arc<str> = format!("mailto:{address}").into();
            push(
                &mut spans,
                &address,
                InlineStyle {
                    link: true,
                    ..style
                },
                Some(&url),
            );
            i = end;
            continue;
        }
        if !code
            && c == '&'
            && let Some((decoded, used)) = entity_at(&chars, i)
        {
            push_char(&mut spans, decoded, style);
            i += used;
            continue;
        }
        push_char(&mut spans, c, style);
        i += 1;
    }
    rows.push(spans);
    rows
}

/// Whether this punctuation escape belongs to a literal path, regex or shell command.
fn keeps_backslash(chars: &[char], i: usize, next: char) -> bool {
    match next {
        '.' | '_' => {
            let start = chars[..i]
                .iter()
                .rposition(|&c| {
                    c.is_whitespace() || matches!(c, '(' | '[' | '{' | '\'' | '"' | '`')
                })
                .map_or(0, |k| k + 1);
            let prefix = &chars[start..=i];
            let drive = matches!(prefix, [letter, ':', '\\', ..] if letter.is_ascii_alphabetic());
            let named = chars
                .get(i + 2)
                .is_some_and(|&c| c.is_alphanumeric() || matches!(c, '_' | '-'));
            // A leading anchor and a class escape distinguish a regex from prose such as `v1\.2`.
            let regex = next == '.'
                && prefix.starts_with(&['^'])
                && prefix.windows(2).enumerate().any(|(k, pair)| {
                    matches!(pair, ['\\', 'd' | 'D' | 'w' | 'W' | 's' | 'S']) && !escaped(prefix, k)
                });
            (drive && named) || regex
        }
        ';' if i > 0
            && chars[i - 1].is_whitespace()
            && chars.get(i + 2).is_none_or(|c| c.is_whitespace()) =>
        {
            // The separate `\;` argument terminates the action, not the shell command.
            let mut words = chars[..i]
                .rsplit(|&c| c == '\n')
                .next()
                .unwrap_or_default()
                .split(|c| c.is_whitespace());
            words.any(|word| word == ['f', 'i', 'n', 'd'])
                && words.any(|word| {
                    matches!(
                        word,
                        ['-', 'e', 'x', 'e', 'c'] | ['-', 'e', 'x', 'e', 'c', 'd', 'i', 'r']
                    )
                })
        }
        _ => false,
    }
}

/// Whether the marker at `k` follows an odd run of backslashes, which makes it text.
fn escaped(chars: &[char], k: usize) -> bool {
    chars[..k].iter().rev().take_while(|&&c| c == '\\').count() % 2 == 1
}

/// Whether the `***` at `k` can close bold and italic together.
fn closes_triple(chars: &[char], k: usize) -> bool {
    k > 0
        && chars[k..].starts_with(&['*', '*', '*'])
        && !chars[k - 1].is_whitespace()
        && !escaped(chars, k)
        && ends_word(&chars[k + 3..])
}

/// Whether a `***` outside code closes later in the paragraph, searching from `from`.
fn triple_closes_later(chars: &[char], from: usize, mut code: bool) -> bool {
    for k in from..chars.len() {
        match chars[k] {
            '`' if code || !escaped(chars, k) => code = !code,
            '\n' => code = code && code_closes_later(chars, k + 1),
            '*' if !code && closes_triple(chars, k) => return true,
            _ => {}
        }
    }
    false
}

/// The target of a link from the text between its parentheses: the part inside `<>`, or the
/// text before a quoted or parenthesized title, with backslash escapes read.
fn link_target(inside: &[char]) -> String {
    let text: String = inside.iter().collect();
    let text = text.trim();
    let dest = match text.strip_prefix('<').and_then(|rest| rest.split_once('>')) {
        Some((dest, _)) => dest,
        None => text
            .split_once(char::is_whitespace)
            .filter(|(_, title)| {
                let title = title.trim_start();
                [('"', '"'), ('\'', '\''), ('(', ')')]
                    .iter()
                    .any(|&(open, close)| {
                        title.len() > 1 && title.starts_with(open) && title.ends_with(close)
                    })
            })
            .map_or(text, |(dest, _)| dest),
    };
    let mut out = String::with_capacity(dest.len());
    let mut chars = dest.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(&next) if c == '\\' && next.is_ascii_punctuation() => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// Appends `text` in `style` pointing at `url`, merging into the previous span when both match.
fn push(spans: &mut Vec<Span>, text: &str, style: InlineStyle, url: Option<&Arc<str>>) {
    match spans.last_mut() {
        Some(last) if last.style == style && last.url.as_ref() == url => last.text.push_str(text),
        _ => spans.push(Span {
            text: text.to_string(),
            style,
            url: url.cloned(),
        }),
    }
}

fn push_char(spans: &mut Vec<Span>, c: char, style: InlineStyle) {
    let mut buf = [0u8; 4];
    push(spans, c.encode_utf8(&mut buf), style, None);
}

/// Whether the marker at `k` follows text it can close: not a space, an opening bracket, or a
/// quote that itself opens there.
fn follows_text(chars: &[char], k: usize) -> bool {
    let opens = |c: char| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '<' | '“' | '‘');
    match chars[..k] {
        [] => false,
        [.., '"' | '\''] => chars[..k - 1].last().is_some_and(|&c| !opens(c)),
        [.., c] => !opens(c),
    }
}

/// Whether code open at the line break before `from` closes later in the paragraph. The next
/// backtick must follow text and not run into a word, and the backticks after it on its line
/// must pair up, or leave one that opens a further span: after a space or `(`, before a word.
fn code_closes_later(chars: &[char], from: usize) -> bool {
    chars[from..]
        .iter()
        .position(|&c| c == '`')
        .is_some_and(|n| {
            let k = from + n;
            if !follows_text(chars, k) || chars.get(k + 1).is_some_and(|c| c.is_alphanumeric()) {
                return false;
            }
            // After the closer, backslashes only escape ticks outside code.
            let (count, last) = (k + 1..chars.len())
                .take_while(|&j| chars[j] != '\n')
                .filter(|&j| chars[j] == '`')
                .fold((0, k), |(count, last), j| {
                    if count % 2 == 1 || !escaped(chars, j) {
                        (count + 1, j)
                    } else {
                        (count, last)
                    }
                });
            count % 2 == 0
                || (matches!(chars[last - 1], ' ' | '(')
                    && chars.get(last + 1).is_some_and(|c| c.is_alphanumeric()))
        })
}

/// Whether bold open at the line break before `from` closes later in the paragraph: the next
/// `**` outside code must follow text and end a word, or it opens a span of its own. A quoted
/// `'**'` names the marker, so the search passes it. The last two stars of a longer run close
/// bold only when an italic is open to close the first star; otherwise the run is literal.
fn bold_closes_later(chars: &[char], from: usize, mut code: bool, mut italic: bool) -> bool {
    for k in from..chars.len() {
        match chars[k] {
            '`' if code || !escaped(chars, k) => code = !code,
            '\n' => {
                code = code && code_closes_later(chars, k + 1);
                italic = italic
                    && (triple_closes_later(chars, k + 1, code)
                        || closes_later(chars, k + 1, '*', 1, code));
            }
            '*' if !code
                && !escaped(chars, k)
                && chars.get(k + 1) == Some(&'*')
                && chars.get(k + 2) != Some(&'*')
                && (chars.get(k.wrapping_sub(1)) != Some(&'*') || italic)
                && !(matches!(chars[k - 1], '"' | '\'')
                    && chars.get(k + 2) == Some(&chars[k - 1])) =>
            {
                return follows_text(chars, k) && ends_word(&chars[k + 2..]);
            }
            '*' if !code
                && !escaped(chars, k)
                && chars.get(k + 1) != Some(&'*')
                && (k == 0 || chars[k - 1] != '*') =>
            {
                if italic {
                    if !chars[k - 1].is_whitespace() && ends_word(&chars[k + 1..]) {
                        italic = false;
                    }
                } else if starts_word(chars, k)
                    && chars.get(k + 1).is_some_and(|c| !c.is_whitespace())
                    && (has_italic_closer(
                        &chars[..chars[k..]
                            .iter()
                            .position(|&c| c == '\n')
                            .map_or(chars.len(), |n| k + n)],
                        k,
                        '*',
                    ) || closes_later(chars, k + 1, '*', 1, code))
                {
                    italic = true;
                }
            }
            _ => {}
        }
    }
    false
}

/// `**x**`, `__x:__` or `(*x*)` around plain prose, where the rules in `parse_rows` can
/// leave the markers on screen: beside a bracket or a dash, and for `__`, which they read as
/// italic. Returns the closer's index and the marker's length. Code is told apart by the text
/// between: an operator, a bracket or a slash there means no pair.
fn prose_pair(chars: &[char], i: usize) -> Option<(usize, usize)> {
    let mark = chars[i];
    let before = i.checked_sub(1).map(|k| chars[k]);
    let len = if chars.get(i + 1) == Some(&mark) {
        2
    } else {
        1
    };
    // A bracket in prose follows a space; one after a name, as in `f(**x`, is a call.
    let bracket =
        matches!(before, Some('(' | '[')) && (i < 2 || matches!(chars[i - 2], ' ' | '\n'));
    let placed = match (mark, len) {
        ('*', 2) => bracket || matches!(before, None | Some(' ' | '\n' | '—' | '–')),
        ('_', 2) => bracket || matches!(before, None | Some(' ' | '\n')),
        ('*', 1) => bracket,
        _ => false,
    };
    let start = i + len;
    if !placed
        || !chars
            .get(start)
            .is_some_and(|&c| c.is_alphanumeric() || c == '`')
        || chars[start..].starts_with(&['`', '`'])
    {
        return None;
    }
    let mut close = start;
    loop {
        match *chars.get(close)? {
            // A code span is one unit, whatever it holds.
            '`' => {
                close += 1 + chars[close + 1..]
                    .iter()
                    .position(|&c| c == '`' || c == '\n')?;
                if chars[close] != '`' {
                    return None;
                }
            }
            // An underscore inside a name, as in `max_size`.
            '_' if chars[close - 1].is_alphanumeric()
                && chars.get(close + 1).is_some_and(|c| c.is_alphanumeric()) => {}
            c if c == mark => break,
            c if c.is_alphanumeric()
                || matches!(c, ' ' | '-' | '\'' | '’' | '.' | ',' | ':' | '!' | '?') => {}
            _ => return None,
        }
        close += 1;
    }
    let last = chars[close - 1];
    if !(last.is_alphanumeric() || matches!(last, '`' | '.' | ':' | '!' | '?'))
        || (len == 2 && chars.get(close + 1) != Some(&mark))
        || chars.get(close + len) == Some(&mark)
    {
        return None;
    }
    let rest = &chars[close + len..];
    let ends = match rest {
        _ if len == 1 => rest.first() == Some(&')'),
        [] | [' ' | '\n' | ')' | ']' | '—' | '–', ..] => true,
        [',' | '.' | ';' | ':' | '!' | '?', after @ ..] => {
            matches!(
                after.first(),
                None | Some(' ' | '\n' | ')' | ']' | '—' | '–')
            )
        }
        _ => false,
    };
    // `__init__` is a name; `__Note:__` holds more than one.
    let prose = mark != '_'
        || chars[start..close]
            .iter()
            .any(|&c| matches!(c, ' ' | ':' | '.' | ',' | '!' | '?'));
    (ends && prose).then_some((close, len))
}

/// The index after a `__name__` that starts at `i` and ends a word or precedes a call paren.
fn dunder_end(chars: &[char], i: usize) -> Option<usize> {
    if !starts_word(chars, i) || !chars[i..].starts_with(&['_', '_']) {
        return None;
    }
    let after = i + chars[i..]
        .iter()
        .take_while(|&&c| c.is_alphanumeric() || c == '_')
        .count();
    let name = &chars[i..after];
    (name.len() > 4
        && name[2] != '_'
        && name.ends_with(&['_', '_'])
        && (ends_word(&chars[after..]) || chars.get(after) == Some(&'(')))
    .then_some(after)
}

/// Whether the `**` at `i` opens bold: where a word starts, even with no closer yet, so a
/// streamed reply is bold from the start. Before `/` or a space it is a glob or an operator
/// unless the next `**` closes it.
fn opens_bold(chars: &[char], i: usize, italic: bool) -> bool {
    if !starts_word(chars, i) {
        return false;
    }
    let quoted = i > 0 && matches!(chars[i - 1], '"' | '\'' | '\u{201c}' | '\u{2018}');
    if quoted && !bold_closes_later(chars, i + 2, false, italic) {
        return false;
    }
    let glob = match chars.get(i + 2) {
        Some('/') => true,
        Some(' ') => false,
        _ => return true,
    };
    let mut code = false;
    for k in i + 2..chars.len() {
        match chars[k] {
            '`' if code || !escaped(chars, k) => code = !code,
            // In a glob, a `**` after `/` is another path segment.
            '*' if !code
                && !escaped(chars, k)
                && chars.get(k + 1) == Some(&'*')
                && !(glob && chars[k - 1] == '/') =>
            {
                return ends_word(&chars[k + 2..]) && !(glob && chars[k - 1].is_whitespace());
            }
            _ => {}
        }
    }
    false
}

/// Whether a `~~` that ends a word follows the opener, whose text starts at `from`, so an opener
/// without one stays literal text.
fn has_strike_closer(chars: &[char], from: usize) -> bool {
    (from + 1..chars.len().saturating_sub(1)).any(|k| {
        chars[k] == '~'
            && !escaped(chars, k)
            && chars[k + 1] == '~'
            && !chars[k - 1].is_whitespace()
            && ends_word(&chars[k + 2..])
    })
}

/// The end of a bare `http://` or `https://` URL that starts at `start`, where no alphanumeric
/// precedes it. It runs to the next space, quote, backtick or angle bracket, less trailing
/// punctuation and a closing bracket the URL did not open.
fn bare_url_end(chars: &[char], start: usize) -> Option<usize> {
    if chars[start] != 'h' || (start > 0 && chars[start - 1].is_alphanumeric()) {
        return None;
    }
    let rest = &chars[start..];
    let scheme = ["https://", "http://"]
        .iter()
        .find(|scheme| rest.iter().copied().take(scheme.len()).eq(scheme.chars()))?;
    let mut end = start
        + rest
            .iter()
            .position(|&c| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`'))
            .unwrap_or(rest.len());
    loop {
        let last = chars[end - 1];
        let open = |opener: char| chars[start..end].iter().filter(|&&c| c == opener).count();
        let unbalanced = match last {
            ')' => open(')') > open('('),
            ']' => open(']') > open('['),
            _ => false,
        };
        if unbalanced || matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'') {
            end -= 1;
        } else {
            break;
        }
    }
    (end > start + scheme.len()).then_some(end)
}

/// Whether a marker at `i` opens at a word start: the start of the line, after a space or
/// line break, or after another marker, as the inner `_` of `**_both_**`. After a quote it opens
/// only when the marker run is followed by a letter or digit, as in `"**bold**"` and `'*italic*'`.
/// Any other glued position, as in `un**believ**able` or `src/**/*.rs`, stays literal.
fn starts_word(chars: &[char], i: usize) -> bool {
    let quote = |c: char| matches!(c, '"' | '\'' | '\u{201c}' | '\u{2018}');
    match chars[..i].last() {
        None | Some(' ' | '\n' | '*') => true,
        Some(&c) if quote(c) => {
            let marker = chars[i];
            let run = chars[i..].iter().take_while(|&&n| n == marker).count();
            run >= 2 && matches!(marker, '*' | '_' | '~')
                && chars.get(i + run).is_some_and(|n| n.is_alphanumeric())
        }
        _ => false,
    }
}

/// Whether the text after a marker ends a word: the end of the text, a space or line break,
/// optionally after a run of sentence punctuation (`, . ; : ? ! " ' ’ ”`), as in `*italic*?` and
/// `**bold**"`. An em or en dash ends a word by itself, as in `*dash*—done`.
fn ends_word(rest: &[char]) -> bool {
    if matches!(rest.first(), Some('—' | '–')) {
        return true;
    }
    let run = rest
        .iter()
        .take_while(|&&c| {
            matches!(
                c,
                ',' | '.' | ';' | ':' | '?' | '!' | '"' | '\'' | '\u{2019}' | '\u{201d}'
            )
        })
        .count();
    rest.get(run).is_none_or(|c| c.is_whitespace())
}

/// A single underscore can mark italic, but not an underscore in a run such as `__name__`.
fn single_underscore(chars: &[char], i: usize) -> bool {
    chars.get(i + 1) != Some(&'_') && (i == 0 || chars[i - 1] != '_' || escaped(chars, i - 1))
}

/// Whether a marker at `open` has a closer later on the line: the same char where `ends_word`
/// holds and the char before it is not whitespace. An opener without one is literal text.
fn has_italic_closer(chars: &[char], open: usize, c: char) -> bool {
    (open + 1..chars.len()).any(|j| {
        chars[j] == c
            && !escaped(chars, j)
            && (c != '_' || single_underscore(chars, j))
            && !chars[j - 1].is_whitespace()
            && ends_word(&chars[j + 1..])
    })
}

/// Whether italic or strike open before `from` closes later in the paragraph. Its marker is a
/// run of `len` `mark`s: the first one outside code that can close or open a span must close.
fn closes_later(chars: &[char], from: usize, mark: char, len: usize, mut code: bool) -> bool {
    let mut k = from;
    while k < chars.len() {
        match chars[k] {
            '`' if code || !escaped(chars, k) => code = !code,
            '\n' => code = code && code_closes_later(chars, k + 1),
            c if c == mark && !code && !escaped(chars, k) => {
                let run = chars[k..].iter().take_while(|&&n| n == mark).count();
                if run == len {
                    let after = &chars[k + len..];
                    if !chars[k - 1].is_whitespace() && ends_word(after) {
                        return true;
                    }
                    if starts_word(chars, k) && after.first().is_some_and(|n| !n.is_whitespace()) {
                        return false;
                    }
                }
                k += run;
                continue;
            }
            _ => {}
        }
        k += 1;
    }
    false
}

/// `[label](url)` starting at `start`, where the label's brackets balance outside its code spans
/// and the url's own brackets and parens balance. A `!` before it makes it an image, whose label
/// may be empty. Glued to a name or a bracket, as in `array[i](x)` or `vec![i](x)`, it is a call
/// unless the url holds `://`. Returns the index of the label's `]`
/// and of the url's `)`.
fn link_at(chars: &[char], start: usize) -> Option<(usize, usize)> {
    let mut label_end = start + 1;
    let mut depth = 0usize;
    loop {
        match *chars.get(label_end)? {
            '[' | ']' | '`' if escaped(chars, label_end) => {}
            ']' if depth == 0 => break,
            ']' => depth -= 1,
            '[' => depth += 1,
            // A bracket inside a code span is text; a backtick with no partner is too.
            '`' => {
                if let Some(n) = chars[label_end + 1..]
                    .iter()
                    .position(|&c| matches!(c, '`' | '\n'))
                    && chars[label_end + 1 + n] == '`'
                {
                    label_end += n + 1;
                }
            }
            '\n' => return None,
            _ => {}
        }
        label_end += 1;
    }
    let image = start > 0 && chars[start - 1] == '!';
    if (label_end == start + 1 && !image) || chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let first = start - usize::from(image);
    // A `)` before an image ends the image or link beside it, not a call.
    let glued = first > 0
        && (chars[first - 1].is_ascii_alphanumeric()
            || matches!(chars[first - 1], '_' | ']')
            || (!image && chars[first - 1] == ')'));
    let url_start = label_end + 2;
    let (mut parens, mut brackets) = (0usize, 0usize);
    for (k, &c) in chars.iter().enumerate().skip(url_start) {
        match c {
            '(' | ')' | '[' | ']' if escaped(chars, k) => {}
            '(' => parens += 1,
            ')' if parens > 0 => parens -= 1,
            ')' => {
                let url = k > url_start
                    && brackets == 0
                    && (!glued || chars[url_start..k].windows(3).any(|w| w == [':', '/', '/']));
                return url.then_some((label_end, k));
            }
            '[' => brackets += 1,
            ']' => brackets = brackets.checked_sub(1)?,
            '\n' => return None,
            _ => {}
        }
    }
    None
}

fn is_email_local(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn email_end(chars: &[char], start: usize) -> Option<usize> {
    if !is_email_local(*chars.get(start)?) || (start > 0 && is_email_local(chars[start - 1])) {
        return None;
    }
    let local_end = start
        + chars[start..]
            .iter()
            .take_while(|&&c| is_email_local(c))
            .count();
    if chars.get(local_end) != Some(&'@') {
        return None;
    }
    let domain_start = local_end + 1;
    let run = chars[domain_start..]
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        .count();
    let mut domain_end = domain_start + run;
    while domain_end > domain_start && chars[domain_end - 1] == '.' {
        domain_end -= 1;
    }
    let domain = &chars[domain_start..domain_end];
    let dot = domain.iter().rposition(|&c| c == '.')?;
    let (head, tld) = (&domain[..dot], &domain[dot + 1..]);
    let valid = head.split(|&c| c == '.').all(|label| !label.is_empty())
        && tld.len() >= 2
        && tld.iter().all(|c| c.is_ascii_alphabetic());
    valid.then_some(domain_end)
}

const NAMED_ENTITIES: [(&str, char); 11] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("copy", '\u{a9}'),
    ("reg", '\u{ae}'),
    ("nbsp", '\u{a0}'),
    ("hellip", '\u{2026}'),
    ("mdash", '\u{2014}'),
    ("ndash", '\u{2013}'),
];

/// Longest entity body (between `&` and `;`) the walk reads, so a stray `&` costs a bounded scan.
const MAX_ENTITY_BODY: usize = 10;

fn entity_at(chars: &[char], start: usize) -> Option<(char, usize)> {
    let window = &chars[start + 1..];
    let semi = window
        .iter()
        .take(MAX_ENTITY_BODY + 1)
        .position(|&c| c == ';')?;
    let body = &window[..semi];
    let decoded = match body.first() {
        Some('#') => numeric_entity(&body[1..]),
        _ => NAMED_ENTITIES
            .iter()
            .find(|(name, _)| body.iter().copied().eq(name.chars()))
            .map(|&(_, c)| c),
    }?;
    Some((decoded, semi + 2))
}

/// Code point of a numeric reference body after `#`: decimal, or hex after `x` or `X`.
fn numeric_entity(after_hash: &[char]) -> Option<char> {
    let (radix, digits) = match after_hash.first() {
        Some('x' | 'X') => (16, &after_hash[1..]),
        _ => (10, after_hash),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: u32 = 0;
    for &c in digits {
        value = value.checked_mul(radix)?.checked_add(c.to_digit(radix)?)?;
    }
    char::from_u32(value).filter(|&c| c != '\0')
}

fn count_indent(line: &str) -> usize {
    let mut cols = 0usize;
    for c in line.chars() {
        match c {
            ' ' => cols += 1,
            '\t' => cols += 4,
            _ => break,
        }
    }
    (cols / 2).min(8)
}

/// Whether a list marker is followed by the end of the line, a space or a tab.
fn ends_marker(after: &str) -> bool {
    after.is_empty() || after.starts_with([' ', '\t'])
}

fn list_item(line: &str) -> Option<(usize, Marker, &str)> {
    let indent = count_indent(line);
    let rest = line.trim_start();
    if let Some(after) = rest.strip_prefix(|c: char| matches!(c, '-' | '*' | '+'))
        && ends_marker(after)
    {
        let text = after.trim();
        for (box_text, done) in [("[ ]", false), ("[x]", true), ("[X]", true)] {
            if let Some(task) = text.strip_prefix(box_text)
                && ends_marker(task)
            {
                return Some((indent, Marker::Task { done }, task.trim()));
            }
        }
        return Some((indent, Marker::Bullet, text));
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let delimiter = rest[digits..]
        .chars()
        .next()
        .filter(|&c| matches!(c, '.' | ')'))?;
    let after = &rest[digits + 1..];
    if !ends_marker(after) {
        return None;
    }
    Some((
        indent,
        Marker::Number(rest[..digits].parse().ok()?, delimiter),
        after.trim(),
    ))
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let text = rest.trim();
    // A closing run of `#` is a mark only after a space, so `C#` and `a #b` keep theirs.
    let body = text.trim_end_matches('#');
    let text = if body.is_empty() || body.ends_with([' ', '\t']) {
        body.trim_end()
    } else {
        text
    };
    Some((hashes as u8, text))
}

fn is_rule(line: &str) -> bool {
    let mut marks = line.trim().chars().filter(|&c| !matches!(c, ' ' | '\t'));
    let Some(first) = marks.next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1;
    for c in marks {
        if c != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

/// The nesting depth of a quote line and its text after every leading `>` marker. Each marker
/// takes one following space.
fn quote_text(line: &str) -> Option<(usize, &str)> {
    quote_markers(line, usize::MAX)
}

/// `quote_text` that takes at most `max` markers, which must be at least 1.
fn quote_markers(line: &str, max: usize) -> Option<(usize, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let mut rest = line[indent..].strip_prefix('>')?;
    rest = rest.strip_prefix(' ').unwrap_or(rest);
    let mut depth = 1;
    // CommonMark allows spaces between the markers: `>  > x` is a depth-2 quote.
    while depth < max
        && let Some(inner) = rest.trim_start_matches(' ').strip_prefix('>')
    {
        rest = inner.strip_prefix(' ').unwrap_or(inner);
        depth += 1;
    }
    Some((depth, rest))
}

/// The quote depth of a line (0 outside a quote) and its text after the `>` markers.
fn table_text(line: &str) -> (usize, &str) {
    quote_text(line).unwrap_or((0, line))
}

/// Deepest indent, in columns, at which a fence line opens or closes. This flat parser has no
/// container model, so a fence inside a list item sits at the item's content indent, not zero.
const MAX_FENCE_INDENT: usize = 8;

/// Opening fence run: up to `MAX_FENCE_INDENT` leading spaces, then a run of 3+ backticks or
/// 3+ tildes. Returns the fence char, the run length and the indent it opened at.
fn opening_fence(line: &str) -> Option<(char, usize, usize)> {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    if indent > MAX_FENCE_INDENT {
        return None;
    }
    let trimmed = &line[indent..];
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let fence_len = trimmed.chars().take_while(|c| *c == first).count();
    if fence_len < 3 {
        return None;
    }
    // CommonMark: a backtick fence's info string may not contain a backtick. Such a line is
    // inline code, not an opener, and must not swallow the rest of the reply.
    if first == '`' && trimmed[fence_len..].contains('`') {
        return None;
    }
    Some((first, fence_len, indent))
}

/// The fence a bullet or numbered item opens with its own text, as in "- ```sh": the fence char,
/// the run length and the column the run starts at, which its code lines are indented to. The info
/// string is at most one word, so an item that only talks about a fence stays text.
fn item_fence(line: &str, marker: Marker, rest: &str) -> Option<(char, usize, usize)> {
    if matches!(marker, Marker::Task { .. }) {
        return None;
    }
    let (ch, len, _) = opening_fence(rest)?;
    let column = line.find(ch)?;
    (column <= MAX_FENCE_INDENT && !rest[len..].trim().contains(char::is_whitespace))
        .then_some((ch, len, column))
}

/// Closing fence: same char as the opener, run at least as long, nothing but whitespace after
/// it. A fenced line carrying an info string (e.g. ` ```rust ` mid-block) never closes.
fn is_closing_fence(line: &str, fence_char: char, min_len: usize) -> bool {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    if indent > MAX_FENCE_INDENT {
        return false;
    }
    let trimmed = &line[indent..];
    let fence_len = trimmed.chars().take_while(|c| *c == fence_char).count();
    if fence_len < min_len {
        return false;
    }
    trimmed[fence_len..].trim().is_empty()
}

/// Drops up to `indent` leading spaces, so a fenced line keeps its relative indentation.
fn strip_indent(line: &str, indent: usize) -> &str {
    let spaces = line.chars().take_while(|c| *c == ' ').count();
    &line[spaces.min(indent)..]
}

/// Language tag after an opening fence run: the first whitespace-separated token of the info
/// string, if any.
fn fence_info_lang(line: &str, fence_char: char) -> Option<String> {
    let trimmed = line.trim_start_matches(' ');
    let info = trimmed.trim_start_matches(fence_char);
    info.split_whitespace().next().map(str::to_string)
}
