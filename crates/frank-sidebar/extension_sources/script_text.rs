//! Donor source reads for the pi and opencode rows: the calls and object keys a JS or TS module declares, and a JSONC
//! config read as JSON. Strings, template literals, comments and regex literals are skipped, so a name mentioned in a
//! comment, or built at run time, never counts as a declaration.

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn skip_ws(text: &str, mut at: usize) -> usize {
    let bytes = text.as_bytes();
    while at < bytes.len() && bytes[at].is_ascii_whitespace() {
        at += 1;
    }
    at
}

/// The byte index of the next token, with whitespace and comments skipped.
fn skip_trivia(text: &str, mut at: usize) -> usize {
    loop {
        let next = skip_ws(text, at);
        let bytes = text.as_bytes();
        let comment = bytes.get(next) == Some(&b'/') && matches!(bytes.get(next + 1), Some(b'/') | Some(b'*'));
        if !comment {
            return next;
        }
        at = skip_atom(text, next);
    }
}

/// Whether the `/` at `at` opens a regex literal: true where an expression may start, false after a value.
fn regex_position(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let mut cursor = at;
    while cursor > 0 {
        let prev = bytes[cursor - 1];
        if prev.is_ascii_whitespace() {
            cursor -= 1;
            continue;
        }
        // A keyword before the slash takes an expression after it, so `return /x/` opens a regex.
        if is_ident(prev) {
            let mut start = cursor - 1;
            while start > 0 && is_ident(bytes[start - 1]) {
                start -= 1;
            }
            let word = text.get(start..cursor).unwrap_or_default();
            if matches!(
                word,
                "return"
                    | "typeof"
                    | "instanceof"
                    | "in"
                    | "of"
                    | "case"
                    | "do"
                    | "else"
                    | "void"
                    | "delete"
                    | "new"
                    | "yield"
                    | "await"
                    | "throw"
            ) {
                return true;
            }
        }
        return matches!(
            prev,
            b'(' | b','
                | b'='
                | b':'
                | b'['
                | b'!'
                | b'&'
                | b'|'
                | b'?'
                | b'{'
                | b'}'
                | b';'
                | b'+'
                | b'-'
                | b'*'
                | b'%'
                | b'^'
                | b'<'
                | b'>'
                | b'~'
        );
    }
    true
}

/// The byte index just past the regex literal at `at`, honouring escapes and character classes.
fn skip_regex(text: &str, at: usize) -> usize {
    let bytes = text.as_bytes();
    let mut cursor = at + 1;
    let mut in_class = false;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor += 2,
            b'\n' => return at + 1,
            b'[' => {
                in_class = true;
                cursor += 1;
            }
            b']' => {
                in_class = false;
                cursor += 1;
            }
            b'/' if !in_class => return cursor + 1,
            _ => cursor += 1,
        }
    }
    bytes.len()
}

/// The byte index just past the token at `at`: a quoted string, a template literal, a comment, a regex literal,
/// or one character. A `"` or `'` string never spans a line, so an unmatched quote ends at its newline.
fn skip_atom(text: &str, at: usize) -> usize {
    let bytes = text.as_bytes();
    match bytes[at] {
        b'/' if bytes.get(at + 1) == Some(&b'/') => match text[at..].find('\n') {
            Some(end) => at + end,
            None => bytes.len(),
        },
        b'/' if bytes.get(at + 1) == Some(&b'*') => match text[at + 2..].find("*/") {
            Some(end) => at + 2 + end + 2,
            None => bytes.len(),
        },
        b'/' if regex_position(text, at) => skip_regex(text, at),
        quote @ (b'"' | b'\'') => {
            let mut cursor = at + 1;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'\\' => cursor += 2,
                    b'\n' => return at + 1,
                    byte if byte == quote => return cursor + 1,
                    _ => cursor += 1,
                }
            }
            bytes.len()
        }
        b'`' => {
            let mut cursor = at + 1;
            while cursor < bytes.len() {
                if bytes[cursor] == b'\\' {
                    cursor += 2;
                    continue;
                }
                if bytes[cursor] == b'`' {
                    return cursor + 1;
                }
                cursor += 1;
            }
            bytes.len()
        }
        _ => at + 1,
    }
}

/// The byte index just past the `}` matching the `{` at `open`.
fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut cursor = open;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'{' => {
                depth += 1;
                cursor += 1;
            }
            b'}' => {
                depth -= 1;
                cursor += 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            _ => cursor = skip_atom(text, cursor),
        }
    }
    None
}

/// The body inside the object literal at `at`, when `at` is a `{`.
fn object_body_at(text: &str, at: usize) -> Option<&str> {
    let end = matching_brace(text, at)?;
    text.get(at + 1..end - 1)
}

/// The unquoted text of the string literal at `at`, when `at` is a quote.
fn string_at(text: &str, at: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(at)?;
    if quote != b'"' && quote != b'\'' && quote != b'`' {
        return None;
    }
    let end = skip_atom(text, at);
    if end < at + 2 || bytes.get(end - 1) != Some(&quote) {
        return None;
    }
    text.get(at + 1..end - 1).map(str::to_owned)
}

/// Whether `word` starts at `at` as a whole token: a member name (`.on`) or a bare identifier at an identifier boundary.
fn matches_at(text: &str, at: usize, word: &str) -> bool {
    if !text.is_char_boundary(at) || !text[at..].starts_with(word) {
        return false;
    }
    let bytes = text.as_bytes();
    if is_ident(word.as_bytes()[0]) && at > 0 && is_ident(bytes[at - 1]) {
        return false;
    }
    match bytes.get(at + word.len()) {
        Some(next) => !is_ident(*next),
        None => true,
    }
}

/// The byte index of every occurrence of `word` outside strings and comments.
fn word_positions(text: &str, word: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'"' | b'\'' | b'`' | b'/' => cursor = skip_atom(text, cursor),
            _ => {
                if matches_at(text, cursor, word) {
                    out.push(cursor);
                    cursor += word.len();
                } else {
                    cursor += 1;
                }
            }
        }
    }
    out
}

/// The byte index of the first argument of every call to `callee`. The gap before the paren may hold a comment.
fn call_args(text: &str, callee: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    for at in word_positions(text, callee) {
        let open = skip_trivia(text, at + callee.len());
        if bytes.get(open) != Some(&b'(') {
            continue;
        }
        out.push(skip_trivia(text, open + 1));
    }
    out
}

/// The unquoted text of the static string at `at`. A template literal carrying `${...}` builds its text at run time,
/// so it is no value.
fn static_at(text: &str, at: usize) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.get(at) == Some(&b'`') {
        let end = skip_atom(text, at);
        let body = text.get(at + 1..end.saturating_sub(1))?;
        if body.contains("${") {
            return None;
        }
        return Some(body.to_owned());
    }
    string_at(text, at)
}

/// The body of every `callee({...})` call whose first argument is an object literal.
pub(crate) fn call_object_bodies<'a>(text: &'a str, callee: &str) -> Vec<&'a str> {
    call_args(text, callee)
        .into_iter()
        .filter_map(|arg| object_body_at(text, arg))
        .collect()
}

/// The body of every object literal a `return` statement yields.
pub(crate) fn return_object_bodies(text: &str) -> Vec<&str> {
    word_positions(text, "return")
        .into_iter()
        .filter_map(|at| object_body_at(text, skip_ws(text, at + "return".len())))
        .collect()
}

/// The body of every object literal an arrow function returns in its parenthesized form, `=> ({...})`. A bare
/// `=> {` opens a block body, not an object, and is left alone.
pub(crate) fn arrow_object_bodies(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    for at in word_positions(text, "=>") {
        let open_paren = skip_ws(text, at + 2);
        if bytes.get(open_paren) != Some(&b'(') {
            continue;
        }
        let brace = skip_ws(text, open_paren + 1);
        if let Some(body) = object_body_at(text, brace) {
            out.push(body);
        }
    }
    out
}

/// The byte index of the `,` closing the entry whose value starts at `value`.
fn entry_end(body: &str, value: usize) -> usize {
    let bytes = body.as_bytes();
    let mut depth = 0i32;
    let mut cursor = value;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'{' | b'(' | b'[' => {
                depth += 1;
                cursor += 1;
            }
            b'}' | b')' | b']' => {
                depth = (depth - 1).max(0);
                cursor += 1;
            }
            b',' if depth == 0 => return cursor,
            b'"' | b'\'' | b'`' | b'/' => cursor = skip_atom(body, cursor),
            _ => cursor += 1,
        }
    }
    bytes.len()
}

/// A key at `at`: a quoted string or a bare identifier.
fn read_key(body: &str, at: usize) -> Option<(String, usize)> {
    let bytes = body.as_bytes();
    match bytes[at] {
        b'"' | b'\'' | b'`' => {
            let end = skip_atom(body, at);
            Some((string_at(body, at)?, end))
        }
        byte if is_ident(byte) => {
            let mut end = at;
            while end < bytes.len() && is_ident(bytes[end]) {
                end += 1;
            }
            let word = body.get(at..end)?;
            if word == "case" || word == "default" {
                return None;
            }
            Some((word.to_owned(), end))
        }
        _ => None,
    }
}

/// Every key of an object body with the byte index of its value. Entries are read one at a time, so a `:` inside a
/// value is never read as a key.
pub(crate) fn object_entries(body: &str) -> Vec<(String, usize)> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        cursor = skip_ws(body, cursor);
        if bytes.get(cursor) == Some(&b',') {
            cursor += 1;
            continue;
        }
        if bytes.get(cursor).is_none() {
            break;
        }
        let Some((key, after_key)) = read_key(body, cursor) else {
            cursor = skip_atom(body, cursor);
            continue;
        };
        let colon = skip_ws(body, after_key);
        if bytes.get(colon) != Some(&b':') {
            cursor = skip_atom(body, cursor);
            continue;
        }
        let value = skip_ws(body, colon + 1);
        out.push((key, value));
        cursor = entry_end(body, value);
    }
    out
}

/// The static string value of `key` in an object body.
pub(crate) fn string_field(body: &str, key: &str) -> Option<String> {
    object_entries(body)
        .into_iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| static_at(body, value))
}

/// The object body at `key` in an object body.
pub(crate) fn object_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    object_entries(body)
        .into_iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| object_body_at(body, value))
}

/// JSONC text reduced to JSON: comments dropped and trailing commas removed.
pub(crate) fn jsonc_to_json(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'"' => {
                let end = skip_atom(text, cursor);
                if let Some(literal) = text.get(cursor..end) {
                    out.push_str(literal);
                }
                cursor = end;
            }
            b'/' if bytes.get(cursor + 1) == Some(&b'/') => cursor = skip_atom(text, cursor),
            b'/' if bytes.get(cursor + 1) == Some(&b'*') => cursor = skip_atom(text, cursor),
            b',' => {
                let next = skip_trivia(text, cursor + 1);
                if !matches!(bytes.get(next), Some(b'}') | Some(b']')) {
                    out.push(',');
                }
                cursor += 1;
            }
            _ => {
                let Some(ch) = text[cursor..].chars().next() else {
                    break;
                };
                out.push(ch);
                cursor += ch.len_utf8();
            }
        }
    }
    out
}
