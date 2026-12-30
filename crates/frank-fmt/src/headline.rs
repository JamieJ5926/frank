//! The one-line headline of an agent's message: the first sentence of it that says something.

/// The first sentence of `body` that carries content, without its markdown marks, in `width` cells: cut after a
/// whole word with `ellipsis` when it is longer. Blank lines, headings, rules, tables, code, JSON, tag lines, a
/// lead-in that ends in `:`, a one-word sentence such as `Done.`, a bare verdict line and a seat canary are passed
/// over. `None` when nothing else is in the body. `measure` gives the cells a text paints.
pub fn headline(
    body: &str,
    width: usize,
    ellipsis: &str,
    measure: impl Fn(&str) -> usize,
) -> Option<String> {
    first_sentence(body).map(|text| clip_words(&text, width, ellipsis, measure))
}

/// Reads `body` paragraph by paragraph, a list item counting as one, up to the first that holds a sentence.
fn first_sentence(body: &str) -> Option<String> {
    let mut paragraph = String::new();
    // The run of marks that opened the code block being passed over.
    let mut fence: Option<&str> = None;
    let mut table = false;
    for raw in body.lines() {
        let mut line = raw.trim();
        while let Some(quoted) = line.strip_prefix("> ") {
            line = quoted.trim_start();
        }
        let run = fence_run(line);
        if let Some(open) = fence {
            if run.starts_with(open) && run.len() == line.len() {
                fence = None;
            }
            continue;
        }
        // A backtick after the opening run makes the line inline code, not a fence.
        let opens = !run.is_empty() && !(run.starts_with('`') && line[run.len()..].contains('`'));
        // A blank line, a rule or a table's divider.
        let rule = line.chars().all(|c| "-*_=|:> ".contains(c));
        if rule && line.contains(['-', '=']) {
            // The text right above it is a heading, or a table's header.
            paragraph.clear();
        }
        table = !line.is_empty() && (table || line.starts_with('|') || rule && line.contains('|'));
        let item = if rule { 0 } else { item_mark(line) };
        let indented = raw.starts_with("    ") || raw.starts_with('\t');
        let code = opens || indented && item == 0 && paragraph.is_empty();
        let tag = line.starts_with('<') && line.ends_with('>');
        // A child's result can hold its yielded data, `data: {…}`.
        let json = line.strip_prefix("data: ").unwrap_or(line).starts_with('{');
        let passed = rule || code || table || tag || json || is_heading(line) || is_canary(line);
        // A sentence ends with its paragraph or list item.
        if passed || item > 0 {
            if let Some(found) = sentence(&paragraph) {
                return Some(found);
            }
            paragraph.clear();
        }
        if opens {
            fence = Some(run);
        }
        let text = &line[item..];
        if passed || paragraph.is_empty() && is_bare(text) {
            continue;
        }
        if !paragraph.is_empty() {
            paragraph.push(' ');
        }
        paragraph.push_str(text);
    }
    sentence(&paragraph)
}

/// The first sentence of `paragraph` that has more than one word. `None` for a lead-in that ends in `:` and for a
/// bold line used as a heading.
fn sentence(paragraph: &str) -> Option<String> {
    let bold = paragraph
        .strip_prefix("**")
        .and_then(|rest| rest.strip_suffix("**"))
        .is_some_and(|inner| !inner.contains("**"));
    let text = unmarked(paragraph);
    let mut out = String::new();
    let mut ended = false;
    let mut words = text.split_whitespace().peekable();
    while let Some(word) = words.next() {
        if !out.is_empty() {
            out.push(' ');
        }
        // These end a sentence with no space after them.
        if let Some((at, stop)) = word.char_indices().find(|(_, c)| "。！？".contains(*c)) {
            out.push_str(&word[..at + stop.len_utf8()]);
            return Some(out);
        }
        out.push_str(word);
        let next_opens = words
            .peek()
            .is_none_or(|next| !next.starts_with(char::is_lowercase));
        ended = next_opens && ends_sentence(word);
        if ended {
            if !is_one_word(&out) {
                return Some(out);
            }
            out.clear();
        }
    }
    let heading = bold && !ended;
    (!out.is_empty() && !out.ends_with(':') && !heading && !is_one_word(&out)).then_some(out)
}

/// Whether `text` is one word of ASCII. Scripts written without spaces put a whole sentence in one.
fn is_one_word(text: &str) -> bool {
    text.is_ascii() && !text.contains(' ')
}

/// Whether `word` closes a sentence: a stop, also inside a closing quote or bracket, but not `e.g.` and its kind.
fn ends_sentence(word: &str) -> bool {
    let word = word.trim_end_matches(['"', '\'', ')', ']', '”', '’']);
    let Some(stem) = word.strip_suffix(['.', '!', '?']) else {
        return false;
    };
    let stem = stem.trim_start_matches(['"', '\'', '(', '[', '“', '‘']);
    let mut chars = stem.chars();
    let short = matches!(
        (chars.next(), chars.next(), chars.next(), chars.next()),
        (Some(a), Some('.'), Some(b), None) if a.is_alphabetic() && b.is_alphabetic()
    );
    !short
}

/// The run of three or more fence marks `line` opens with, or an empty text.
fn fence_run(line: &str) -> &str {
    ['`', '~']
        .into_iter()
        .map(|mark| &line[..line.len() - line.trim_start_matches(mark).len()])
        .find(|run| run.len() >= 3)
        .unwrap_or("")
}

fn is_heading(line: &str) -> bool {
    let text = line.trim_start_matches('#');
    text.len() < line.len() && (text.is_empty() || text.starts_with(' '))
}

/// The bytes of the list marker, and of a task's box, that `line` opens with.
fn item_mark(line: &str) -> usize {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = match digits {
        0 => line.strip_prefix(['-', '*', '+', '•']),
        1..=3 => line[digits..].strip_prefix(['.', ')']),
        _ => None,
    };
    let Some(rest) = rest.filter(|rest| rest.starts_with(char::is_whitespace)) else {
        return 0;
    };
    let rest = rest.trim_start();
    let text = ["[ ] ", "[x] ", "[X] "]
        .into_iter()
        .find_map(|mark| rest.strip_prefix(mark))
        .map_or(rest, str::trim_start);
    line.len() - text.len()
}

/// The seat marker a role's replies end on, such as `SEAT-REVIEWER`.
fn is_canary(line: &str) -> bool {
    line.trim_matches(['`', '*', '_'])
        .strip_prefix("SEAT-")
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Whether `line` says no more than a verdict: capitals (`VERDICT: PASS`, `READY`), commit ids, paths and numbers,
/// after an optional label (`Status: PASS`).
fn is_bare(line: &str) -> bool {
    line.split_whitespace().enumerate().all(|(index, word)| {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != ':');
        let commit = (7..=40).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit());
        let label = index == 0 && word.ends_with(':');
        let capitals = word
            .chars()
            .all(|c| !c.is_alphabetic() || c.is_ascii_uppercase());
        commit || label || capitals || word.contains('/')
    })
}

/// `text` without its inline marks: code, links and images, bold, strike and emphasis. Code keeps what is inside it
/// as written.
fn unmarked(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let used = if let Some((code, used)) = code_span(rest) {
            out.push_str(code);
            used
        } else if let Some((inner, used)) = link(rest).or_else(|| emphasis(rest, &out)) {
            out.push_str(&unmarked(inner));
            used
        } else {
            out.push(first);
            first.len_utf8()
        };
        rest = &rest[used..];
    }
    out
}

/// The code span `text` opens with: what is inside it, and the bytes it takes with its marks.
fn code_span(text: &str) -> Option<(&str, usize)> {
    let run = text.len() - text.trim_start_matches('`').len();
    if run == 0 {
        return None;
    }
    let (marks, code) = text.split_at(run);
    let end = code.find(marks)?;
    Some((code[..end].trim(), run + end + run))
}

/// The link or image `text` opens with: its label, and the bytes it takes.
fn link(text: &str) -> Option<(&str, usize)> {
    let label = text.strip_prefix('!').unwrap_or(text).strip_prefix('[')?;
    let end = label.find(']').filter(|end| *end > 0)?;
    let target = label[end + 1..].strip_prefix('(')?;
    let close = target.find(|c: char| c == ')' || c.is_whitespace())?;
    let after = target[close..].strip_prefix(')')?;
    Some((&label[..end], text.len() - after.len()))
}

/// The emphasis `text` opens with, where `before` is the text ahead of it: what is inside, and the bytes it takes. A
/// `*` in a path glob or a product, and a `_` inside a name or in `__init__`, is not a mark.
fn emphasis<'a>(text: &'a str, before: &str) -> Option<(&'a str, usize)> {
    let in_name = |c: char| c.is_alphanumeric() || c == '_';
    if before.ends_with(in_name) {
        return None;
    }
    let mark = ["***", "**", "~~", "*", "_"]
        .into_iter()
        .find(|mark| text.starts_with(mark))?;
    let inner = &text[mark.len()..];
    if inner.starts_with(|c: char| c.is_whitespace() || "*_./,;)".contains(c)) {
        return None;
    }
    let (end, _) = inner.match_indices(mark).find(|(at, _)| {
        *at > 0
            && !inner[..*at].ends_with(char::is_whitespace)
            && !inner[at + mark.len()..].starts_with(in_name)
    })?;
    Some((&inner[..end], end + 2 * mark.len()))
}

/// `text`, whose words are one space apart, in `width` cells: the whole words that fit, then `ellipsis` when cut. A
/// first word wider than that is cut itself.
pub fn clip_words(
    text: &str,
    width: usize,
    ellipsis: &str,
    measure: impl Fn(&str) -> usize,
) -> String {
    if measure(text) <= width {
        return text.to_owned();
    }
    let room = width.saturating_sub(measure(ellipsis));
    let fits = |end: &usize| measure(&text[..*end]) <= room;
    let words = text.match_indices(' ').map(|(at, _)| at);
    let end = words.take_while(fits).last().or_else(|| {
        text.char_indices()
            .map(|(at, c)| at + c.len_utf8())
            .take_while(fits)
            .last()
    });
    let kept = text[..end.unwrap_or(0)].trim_end_matches([',', ';', ':']);
    format!("{kept}{ellipsis}")
}
