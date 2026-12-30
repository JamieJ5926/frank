//! How one `path` argument splits into several paths.
//!
//! Source: crates/frank-tools/src/read.rs (`split_read_semicolon`, `strip_outer_double_quotes`,
//! `unescape_read_semicolon`).

/// Split only on unescaped semicolons outside one outer double-quoted path and outside braces.
/// Escaped semicolons are unescaped per part, after tokenization.
pub(crate) fn split_read_semicolon(input: &str) -> Vec<String> {
    let input = input.trim();
    let input = if input.len() > 1 && input.starts_with('"') && input.ends_with('"') {
        &input[1..input.len() - 1]
    } else {
        input
    };
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = input.chars();
    let mut brace_depth = 0usize;
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            part.push(ch);
            if let Some(next) = chars.next() {
                part.push(next);
            }
        } else if ch == '{' {
            brace_depth += 1;
            part.push(ch);
        } else if ch == '}' {
            brace_depth = brace_depth.saturating_sub(1);
            part.push(ch);
        } else if ch == ';' && brace_depth == 0 {
            let value = unescape_read_semicolon(&part);
            if !value.is_empty() {
                parts.push(value);
            }
            part.clear();
        } else {
            part.push(ch);
        }
    }
    let value = unescape_read_semicolon(&part);
    if !value.is_empty() {
        parts.push(value);
    }
    parts
}

fn strip_outer_double_quotes(path: &str) -> &str {
    let path = path.trim();
    if path.len() > 1 && path.starts_with('"') && path.ends_with('"') {
        &path[1..path.len() - 1]
    } else {
        path
    }
}

fn unescape_read_semicolon(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    let mut chars = strip_outer_double_quotes(part).chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(';') => out.push(';'),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}
