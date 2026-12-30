//! Fuzzy matching over candidate strings, ported from the TypeScript terminal UI
//! `packages/tui/src/fuzzy.ts` at `746d995`.
//!
//! A query matches when all of its characters appear in the text in order.
//! Lower scores rank first: consecutive runs and word-boundary hits score
//! better, gaps and later positions worse.
//!
//! Scoring indexes UTF-16 code units exactly like the donor's JS, so scores
//! agree with the donor even for non-BMP text.

/// Outcome of matching one query against one text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

fn no_match() -> FuzzyMatch {
    FuzzyMatch {
        matches: false,
        score: 0.0,
    }
}

/// JS `/\s/` (and `String.trim`) set: WhiteSpace plus LineTerminators.
fn is_js_whitespace(unit: u16) -> bool {
    matches!(
        unit,
        0x0009..=0x000D
            | 0x0020
            | 0x00A0
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF
    )
}
fn is_word_boundary_unit(unit: u16) -> bool {
    // '-' | '_' | '.' | '/' | ':'
    is_js_whitespace(unit) || matches!(unit, 0x2D | 0x5F | 0x2E | 0x2F | 0x3A)
}

fn lower_units(s: &str) -> Vec<u16> {
    s.to_lowercase().encode_utf16().collect()
}

fn match_query(query: &[u16], text: &[u16]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch {
            matches: true,
            score: 0.0,
        };
    }
    if query.len() > text.len() {
        return no_match();
    }

    let mut query_index = 0;
    let mut score = 0.0;
    // The donor seeds lastMatchIndex at -1, so a match at position 0 counts as
    // consecutive. Keep the quirk: exact donor scores.
    let mut last_match: i64 = -1;
    let mut consecutive_matches = 0u32;

    while query_index < query.len() {
        let start = (last_match + 1) as usize;
        let found = text
            .iter()
            .enumerate()
            .skip(start)
            .find(|(_, c)| **c == query[query_index])
            .map(|(i, _)| i);
        let Some(i) = found else { break };

        if last_match + 1 == i as i64 {
            consecutive_matches += 1;
            score -= f64::from(consecutive_matches) * 5.0;
        } else {
            consecutive_matches = 0;
            if last_match >= 0 {
                score += (i as i64 - last_match - 1) as f64 * 2.0;
            }
        }

        if i == 0 || is_word_boundary_unit(text[i - 1]) {
            score -= 10.0;
        }

        score += i as f64 * 0.1;

        last_match = i as i64;
        query_index += 1;
    }

    if query_index < query.len() {
        return no_match();
    }

    if query == text {
        score -= 100.0;
    }

    FuzzyMatch {
        matches: true,
        score,
    }
}

/// Swap a leading letter run with a trailing digit run, in either direction
/// (`codex52` <-> `52codex`).
fn swapped_alpha_numeric(query: &str) -> Option<String> {
    let bytes = query.as_bytes();
    let letters_end = bytes.iter().take_while(|b| b.is_ascii_lowercase()).count();
    let digits_start = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if letters_end > 0
        && letters_end < bytes.len()
        && bytes[letters_end..].iter().all(|b| b.is_ascii_digit())
    {
        Some(format!(
            "{}{}",
            &query[letters_end..],
            &query[..letters_end]
        ))
    } else if digits_start > 0
        && digits_start < bytes.len()
        && bytes[digits_start..].iter().all(|b| b.is_ascii_lowercase())
    {
        Some(format!(
            "{}{}",
            &query[digits_start..],
            &query[..digits_start]
        ))
    } else {
        None
    }
}

fn trim_js(query: &str) -> &str {
    let mut s = query;
    while let Some(c) = s.chars().next() {
        if c.len_utf16() == 1 && is_js_whitespace(c as u16) {
            s = &s[c.len_utf8()..];
        } else {
            break;
        }
    }
    while let Some(c) = s.chars().next_back() {
        if c.len_utf16() == 1 && is_js_whitespace(c as u16) {
            s = &s[..s.len() - c.len_utf8()];
        } else {
            break;
        }
    }
    s
}
/// Match `query` against `text`, case-insensitively. Falls back to trying the
/// query with its letter and digit runs swapped, with a +5 penalty.
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    match_prepared(&prepare_token(query), &lower_units(text))
}

/// A query token lowered once: its UTF-16 form, and its lowercase string for the swapped fallback.
struct PreparedToken {
    units: Vec<u16>,
    lower: String,
}

fn prepare_token(query: &str) -> PreparedToken {
    let lower = query.to_lowercase();
    PreparedToken { units: lower.encode_utf16().collect(), lower }
}

/// Match a prepared token against text already lowered to UTF-16.
fn match_prepared(token: &PreparedToken, text_lower: &[u16]) -> FuzzyMatch {
    let primary = match_query(&token.units, text_lower);
    if primary.matches {
        return primary;
    }

    let Some(swapped) = swapped_alpha_numeric(&token.lower) else {
        return primary;
    };
    let swapped_units = lower_units(&swapped);
    let swapped_match = match_query(&swapped_units, text_lower);
    if !swapped_match.matches {
        return primary;
    }
    FuzzyMatch {
        matches: true,
        score: swapped_match.score + 5.0,
    }
}

/// Keep items whose text matches every whitespace- or slash-separated token,
/// best score first. A blank query returns every item in order.
pub fn fuzzy_filter<T: Clone, S: AsRef<str>>(
    items: &[T],
    query: &str,
    get_text: impl Fn(&T) -> S,
) -> Vec<T> {
    let trimmed = trim_js(query);
    if trimmed.is_empty() {
        return items.to_vec();
    }
    let mut tokens: Vec<&str> = Vec::new();
    let mut rest = trimmed;
    while !rest.is_empty() {
        let mut end = rest.len();
        for (i, c) in rest.char_indices() {
            if (c.len_utf16() == 1 && is_js_whitespace(c as u16)) || c == '/' {
                end = i;
                break;
            }
        }
        if end > 0 {
            tokens.push(&rest[..end]);
        }
        rest = &rest[end..];
        let mut next = rest.len();
        for (i, c) in rest.char_indices() {
            if !((c.len_utf16() == 1 && is_js_whitespace(c as u16)) || c == '/') {
                next = i;
                break;
            }
        }
        rest = &rest[next..];
    }
    if tokens.is_empty() {
        return items.to_vec();
    }

    let tokens: Vec<PreparedToken> = tokens.iter().map(|t| prepare_token(t)).collect();

    let mut scored: Vec<(&T, f64)> = Vec::new();
    for item in items {
        let text = get_text(item);
        let text_lower = lower_units(text.as_ref());
        let mut total = 0.0;
        let mut all_match = true;
        // Match through match_prepared, not match_query, so each token gets
        // the donor's swapped letters/digits fallback.
        for token in &tokens {
            let m = match_prepared(token, &text_lower);
            if m.matches {
                total += m.score;
            } else {
                all_match = false;
                break;
            }
        }
        if all_match {
            scored.push((item, total));
        }
    }
    scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().map(|(item, _)| item.clone()).collect()
}

/// The char indexes of `text` that `query` matched, for drawing the match. Whitespace and `/`
/// in the query are ignored. A contiguous, case-insensitive run wins; otherwise each query
/// char takes the first later char equal to it. Empty when `query` has no chars or does not
/// match.
pub fn match_positions(query: &str, text: &str) -> Vec<usize> {
    let wanted: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '/')
        .map(first_lower)
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let have: Vec<char> = text.chars().map(first_lower).collect();
    if let Some(start) = have
        .windows(wanted.len())
        .position(|window| window == wanted.as_slice())
    {
        return (start..start + wanted.len()).collect();
    }
    let mut found = Vec::with_capacity(wanted.len());
    let mut from = 0;
    for want in &wanted {
        let Some(offset) = have[from..].iter().position(|c| c == want) else {
            return Vec::new();
        };
        found.push(from + offset);
        from += offset + 1;
    }
    found
}

fn first_lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}
