//! The anchored edit payload's parser: the `hashline` grammar (`[PATH#TAG]` sections of `PUT` /
//! `CUT` / `REM` / `MV` hunks) and the `sloppy` `<SM:EDIT>` form. The edit tool lowers and applies
//! what it parses; the claim check reads the file paths a payload writes, through `named_paths`, to
//! find the repos an anchored edit wrote to.
//!
//! Source: earlier Frank crates/frank_tools/src/anchored.rs at b134a9536 (dispatch and sloppy), and
//! crates/frank_tools/src/anchored_body.rs at b134a9536, lines 1-313 (hashline body parser).

use anyhow::{Result, anyhow, bail};

/// The file paths an anchored payload writes, as written: each section's file, then the destination of
/// each `MV` in it, in payload order. The claim check reads them to find the repos an anchored edit
/// wrote to. A payload that does not parse writes nothing, so it names none.
pub fn named_paths(payload: &str) -> Vec<String> {
    if is_sloppy(payload) {
        parse_sloppy(payload)
            .map(|sections| sections.into_iter().map(|section| section.path).collect())
            .unwrap_or_default()
    } else {
        parse_hashline(payload)
            .map(|sections| {
                sections
                    .into_iter()
                    .flat_map(|section| {
                        let moves = section.ops.into_iter().filter_map(|op| match op {
                            Op::Mv(dest) => Some(dest),
                            _ => None,
                        });
                        std::iter::once(section.path).chain(moves)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub fn is_sloppy(payload: &str) -> bool {
    payload
        .lines()
        .map(str::trim_start)
        .find(|line| !line.trim().is_empty())
        .map(|line| line.to_ascii_lowercase().starts_with("<sm:edit"))
        .unwrap_or(false)
}

// ── hashline: grammar ───────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum Target {
    Range {
        start: usize,
        end: usize,
    },
    /// `N*`: a syntactic block starting on line N. Refused at lowering, so the line is only
    /// validated where the locator is parsed.
    Block,
    /// `>N*`: a syntactic block after line N, refused as `Block` is.
    BlockAfter,
    Before {
        line: usize,
    },
    After {
        line: usize,
    },
    Eof,
}

#[derive(Debug, Clone)]
pub enum Op {
    Put {
        target: Target,
        register: Option<String>,
        body: Vec<String>,
        had_colon: bool,
    },
    Cut {
        target: Target,
        register: Option<String>,
    },
    Rem,
    Mv(String),
}

/// One file's section of a hashline payload: its path, its snapshot tag and its operations in order.
#[derive(Debug)]
pub struct HashSection {
    pub path: String,
    pub tag: String,
    pub ops: Vec<Op>,
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Trim blank edges and, when every non-empty bare row (one without an explicit `+`) carries a
/// `N:`/`N-M:` read-output prefix, strip it (reference harness `#stripBarePrefixesIfUniform`). A mixed set means
/// the prefix is genuine content and stays.
fn finalize_body(mut rows: Vec<(String, bool)>) -> Vec<String> {
    while rows.first().is_some_and(|(row, _)| row.trim().is_empty()) {
        rows.remove(0);
    }
    while rows.last().is_some_and(|(row, _)| row.trim().is_empty()) {
        rows.pop();
    }
    let mut saw_bare = false;
    let mut all_prefixed = true;
    for (row, explicit) in &rows {
        if *explicit || row.trim().is_empty() {
            continue;
        }
        saw_bare = true;
        if strip_number_prefix(row).is_none() {
            all_prefixed = false;
            break;
        }
    }
    let strip_numbers = saw_bare && all_prefixed;
    rows.into_iter()
        .map(|(row, explicit)| {
            if strip_numbers
                && !explicit
                && let Some(rest) = strip_number_prefix(&row)
            {
                return rest.to_string();
            }
            row
        })
        .collect()
}

/// `123:text` / `123|text` / `123-456:text` (optionally `*`/space prefixed).
fn strip_number_prefix(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'*' || bytes[i] == b'>') {
        i += 1;
    }
    let first = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == first || bytes[first] == b'0' {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    if i < bytes.len() && (bytes[i] == b':' || bytes[i] == b'|') {
        return Some(&line[i + 1..]);
    }
    None
}

fn split_register(text: &str) -> (String, Option<String>) {
    let trimmed = text.trim_end();
    if let Some(at) = trimmed.rfind('@') {
        let name = &trimmed[at + 1..];
        let before = trimmed[..at].trim_end();
        if !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return (before.to_string(), Some(name.to_string()));
        }
    }
    (trimmed.to_string(), None)
}

fn is_range_separator(ch: char) -> bool {
    ch == '-' || ch == '=' || ch == '.' || ch == '\u{2026}' || ch.is_whitespace()
}

fn parse_range(text: &str) -> Option<Target> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let start_first = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == start_first || chars[start_first] == '0' {
        return None;
    }
    let start: usize = chars[start_first..i]
        .iter()
        .collect::<String>()
        .parse()
        .ok()?;
    if i < chars.len() && chars[i] == '*' {
        return Some(Target::Block);
    }
    while i < chars.len() && is_range_separator(chars[i]) {
        i += 1;
    }
    let end_first = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if end_first == i {
        return Some(Target::Range { start, end: start });
    }
    if i != chars.len() {
        return None;
    }
    let end: usize = chars[end_first..i]
        .iter()
        .collect::<String>()
        .parse()
        .ok()?;
    Some(Target::Range { start, end })
}

fn parse_put(rest: &str) -> Result<(Target, Option<String>, bool)> {
    let mut text = rest.trim();
    let had_colon = text.ends_with(':');
    if had_colon {
        text = text[..text.len() - 1].trim_end();
    }
    let (locator, register) = split_register(text);
    let locator = locator.trim();
    if locator.is_empty() {
        bail!("PUT needs a line locator");
    }
    let target = if let Some(after) = locator.strip_prefix('<') {
        let after = after.trim().strip_suffix('*').unwrap_or(after.trim());
        Target::Before {
            line: parse_line(after)?,
        }
    } else if let Some(after) = locator.strip_prefix('>') {
        let after = after.trim();
        if after == "$" {
            Target::Eof
        } else if let Some(block) = after.strip_suffix('*') {
            parse_line(block)?;
            Target::BlockAfter
        } else {
            Target::After {
                line: parse_line(after)?,
            }
        }
    } else {
        parse_range(locator).ok_or_else(|| {
            anyhow!("PUT locator {locator:?} is not a range (N.=M), a block (N*), or a gap (<N / >N / >$)")
        })?
    };
    Ok((target, register, had_colon))
}

fn parse_cut(rest: &str) -> Result<(Target, Option<String>)> {
    let text = rest.trim().trim_end_matches(':').trim_end();
    let (locator, register) = split_register(text);
    let locator = locator.trim();
    let target = parse_range(locator)
        .ok_or_else(|| anyhow!("CUT locator {locator:?} is not a range (N.=M) or a block (N*)"))?;
    Ok((target, register))
}

fn parse_line(text: &str) -> Result<usize> {
    let line: usize = text
        .trim()
        .parse()
        .map_err(|_| anyhow!("expected a line number, got {text:?}"))?;
    if line == 0 {
        bail!("line numbers are 1-based");
    }
    Ok(line)
}

#[derive(Debug)]
enum HeaderOp {
    Put {
        target: Target,
        register: Option<String>,
        had_colon: bool,
    },
    Cut {
        target: Target,
        register: Option<String>,
    },
    Rem,
    Mv(String),
}

fn parse_header(line: &str) -> Result<(String, String)> {
    let inner = line
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| anyhow!("input header must be [PATH#TAG]; got {}", line.trim()))?;
    let hash_at = inner.rfind('#').ok_or_else(|| {
        anyhow!("input header [{inner}] is missing its 4-hex snapshot tag; use [PATH#TAG] from your latest read")
    })?;
    let (path, tag) = inner.split_at(hash_at);
    let tag = &tag[1..];
    if tag.len() != 4 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "input header [{inner}] has tag #{tag}; a tag is exactly 4 hex digits (re-read the file if unsure)"
        );
    }
    if path.is_empty() {
        bail!("input header [] is empty; provide a file path");
    }
    Ok((path.to_string(), tag.to_ascii_uppercase()))
}

fn keyword_after<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest)
    } else {
        None
    }
}

fn header_op(line: &str) -> Option<Result<HeaderOp>> {
    let trimmed = line.trim();
    if let Some(rest) = keyword_after(trimmed, "REM") {
        return Some(if rest.trim().is_empty() {
            Ok(HeaderOp::Rem)
        } else {
            Err(anyhow!("REM takes no argument; got {trimmed}"))
        });
    }
    if let Some(rest) = keyword_after(trimmed, "MV") {
        let dest = rest.trim().trim_matches('"').trim_matches('\'');
        return Some(if dest.is_empty() {
            Err(anyhow!("MV needs a destination path"))
        } else {
            Ok(HeaderOp::Mv(dest.to_string()))
        });
    }
    if let Some(rest) = keyword_after(trimmed, "CUT") {
        return Some(parse_cut(rest).map(|(target, register)| HeaderOp::Cut { target, register }));
    }
    if let Some(rest) = keyword_after(trimmed, "PUT") {
        return Some(
            parse_put(rest).map(|(target, register, had_colon)| HeaderOp::Put {
                target,
                register,
                had_colon,
            }),
        );
    }
    None
}

pub fn parse_hashline(input: &str) -> Result<Vec<HashSection>> {
    let raw_lines: Vec<&str> = input.lines().map(strip_cr).collect();
    let mut sections: Vec<HashSection> = Vec::new();
    let mut current: Option<HashSection> = None;
    let mut index = 0usize;
    while index < raw_lines.len() {
        let line = raw_lines[index];
        let trimmed = line.trim();
        index += 1;
        if trimmed.is_empty() || trimmed == "*** Begin Patch" {
            continue;
        }
        if trimmed == "*** End Patch" || trimmed == "*** Abort" {
            break;
        }
        if trimmed.starts_with('[') {
            let (path, tag) = parse_header(trimmed)?;
            if let Some(section) = current.take() {
                merge_or_push(&mut sections, section);
            }
            current = Some(HashSection {
                path,
                tag,
                ops: Vec::new(),
            });
            continue;
        }
        let Some(section) = current.as_mut() else {
            bail!(
                "input must begin with \"[PATH#TAG]\" on the first non-blank line for anchored edits; got: {trimmed}"
            );
        };
        let Some(op) = header_op(line) else {
            bail!("payload line {trimmed:?} has no preceding hunk header; use PUT/CUT/REM/MV");
        };
        match op? {
            HeaderOp::Put {
                target,
                register,
                had_colon,
            } => {
                let body = if had_colon {
                    let mut rows = Vec::new();
                    while index < raw_lines.len() {
                        let candidate = raw_lines[index];
                        let candidate_trimmed = candidate.trim();
                        if candidate_trimmed.starts_with('[') || header_op(candidate).is_some() {
                            break;
                        }
                        match candidate.strip_prefix('+') {
                            Some(rest) => rows.push((rest.to_string(), true)),
                            None if candidate.trim().is_empty()
                                || strip_number_prefix(candidate).is_some() =>
                            {
                                rows.push((candidate.to_string(), false));
                            }
                            None => {
                                bail!("anchored edit body row must start with '+': {candidate:?}");
                            }
                        }
                        index += 1;
                    }
                    finalize_body(rows)
                } else {
                    Vec::new()
                };
                section.ops.push(Op::Put {
                    target,
                    register,
                    body,
                    had_colon,
                });
            }
            HeaderOp::Cut { target, register } => section.ops.push(Op::Cut { target, register }),
            HeaderOp::Rem => section.ops.push(Op::Rem),
            HeaderOp::Mv(dest) => section.ops.push(Op::Mv(dest)),
        }
    }
    if let Some(section) = current.take() {
        merge_or_push(&mut sections, section);
    }
    if sections.is_empty() {
        bail!("no hashline sections found in input");
    }
    Ok(sections)
}

fn merge_or_push(sections: &mut Vec<HashSection>, mut section: HashSection) {
    if let Some(last) = sections.last_mut()
        && last.path == section.path
    {
        last.ops.append(&mut section.ops);
        return;
    }
    sections.push(section);
}

// ── sloppy ──────────────────────────────────────────────────────────────────

/// One file's section of a sloppy payload: its path, whether `all` is set, and its FIND/PUT pairs.
#[derive(Debug)]
pub struct SloppySection {
    pub path: String,
    pub all: bool,
    pub pairs: Vec<(String, String)>,
}

fn extract_attr(line: &str, name: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let at = lower.find(name)?;
    let after = &line[at + name.len()..];
    let rest = after.trim_start().split_once('=')?.1.trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        return stripped.split_once('"').map(|(value, _)| value.to_string());
    }
    if let Some(stripped) = rest.strip_prefix('\'') {
        return stripped
            .split_once('\'')
            .map(|(value, _)| value.to_string());
    }
    Some(
        rest.split_whitespace()
            .next()?
            .trim_end_matches('>')
            .to_string(),
    )
}

fn parse_open_attrs(line: &str) -> Option<(String, bool)> {
    let lower = line.trim().to_ascii_lowercase();
    if !lower.starts_with("<sm:edit") {
        return None;
    }
    let path = extract_attr(line, "path").or_else(|| extract_attr(line, "file"))?;
    let all = lower.split_whitespace().any(|token| {
        token == "all"
            || token == "all="
            || token.starts_with("all=\"")
            || token.starts_with("all='")
    }) && !lower.contains("all=\"false\"")
        && !lower.contains("all='false'")
        && !lower.contains("all=0");
    Some((path.trim_matches('"').trim_matches('\'').to_string(), all))
}

pub fn parse_sloppy(input: &str) -> Result<Vec<SloppySection>> {
    let mut sections: Vec<SloppySection> = Vec::new();
    let mut current: Option<SloppySection> = None;
    let mut mode: Option<&'static str> = None;
    let mut find: Vec<String> = Vec::new();
    let mut put: Vec<String> = Vec::new();
    let mut pending_find: Option<Vec<String>> = None;

    for raw in input.lines() {
        let line = strip_cr(raw);
        let trimmed = line.trim();
        if let Some((path, all)) = parse_open_attrs(trimmed) {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            current = Some(SloppySection {
                path,
                all,
                pairs: Vec::new(),
            });
            mode = None;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("</SM:EDIT>") {
            if let Some(mut section) = current.take() {
                if let Some(f) = pending_find.take() {
                    section.pairs.push((f.join("\n"), String::new()));
                }
                sections.push(section);
            }
            mode = None;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("<SM:FIND>") {
            mode = Some("find");
            find.clear();
            continue;
        }
        if trimmed.eq_ignore_ascii_case("</SM:FIND>") {
            mode = None;
            pending_find = Some(std::mem::take(&mut find));
            continue;
        }
        if trimmed.eq_ignore_ascii_case("<SM:PUT>") {
            mode = Some("put");
            put.clear();
            continue;
        }
        if trimmed.eq_ignore_ascii_case("</SM:PUT>") {
            mode = None;
            if let Some(f) = pending_find.take()
                && let Some(section) = current.as_mut()
            {
                section.pairs.push((f.join("\n"), put.join("\n")));
            }
            continue;
        }
        match mode {
            Some("find") => find.push(line.to_string()),
            Some("put") => put.push(line.to_string()),
            _ => {
                if !trimmed.is_empty() {
                    bail!("sloppy payload line outside a FIND/PUT block: {trimmed:?}");
                }
            }
        }
    }
    if let Some(mut section) = current.take() {
        if let Some(f) = pending_find.take() {
            section.pairs.push((f.join("\n"), String::new()));
        }
        sections.push(section);
    }
    if sections.is_empty() {
        bail!("no sloppy sections found in input");
    }
    Ok(sections)
}
