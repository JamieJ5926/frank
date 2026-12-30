//! Lowering and apply for anchored edit payloads: `hashline` (hunks over original line numbers,
//! with `@name` registers) and `sloppy` (FIND/PUT pairs), as parsed by
//! `frank_tool_api::anchor_paths`. `prepare` validates every section and returns the new text per
//! file without writing anything; the caller writes each file.
//!
//! Source: earlier Frank crates/frank_tools/src/anchored.rs at b134a9536, lines 1-946 (dispatch,
//! lowering, apply, tag and seen-line guards, sloppy). Tests from
//! crates/frank_tools/tests/all/anchored_edit.rs and edit_provenance.rs at b134a9536.
//! Reshaped: `ToolAllowlist`, `CmdOut`, `CancelToken`, `pinned_path`, `check_escape` and the
//! `then_run` wrappers are dropped; paths resolve through `resolve_to_cwd`; the seen-line guard is
//! `SnapshotStore::check_seen`; the caller performs the write. `apply_edits_with_identity` is
//! dropped: it only fed the retained-provenance update that the v2 store does not expose.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};

use crate::edit_diff::normalize_to_lf;
use crate::snapshot::SnapshotStore;
use frank_fs::path_utils::resolve_to_cwd;
use frank_tool_api::anchor_paths::{Op, Target, is_sloppy, parse_hashline, parse_sloppy};

/// What the caller does with a file once its section validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileAction {
    /// Write `new_text` to `path`.
    Write,
    /// Delete `path`; `new_text` is empty.
    Remove,
    /// Write `new_text` to the destination, then delete `path`.
    Move(PathBuf),
}

/// One validated file. `ops` is the number of hunks or pairs in its section, for the
/// `edited <path> (<n> ops)` summary; `warning` is a syntax note to print after that line.
#[derive(Debug)]
pub(crate) struct AnchoredWrite {
    pub path: PathBuf,
    /// The file text the section was validated against, line endings LF and BOM dropped. The
    /// caller refuses the write when the live file no longer holds it.
    pub validated: String,
    pub new_text: String,
    pub ops: usize,
    pub warning: Option<String>,
    pub action: FileAction,
}

/// Validate every section of an anchored payload against the live files and the snapshot store,
/// returning the per-file result. Writes nothing.
pub(crate) async fn prepare(
    cwd: &Path,
    payload: &str,
    store: &SnapshotStore,
    index: Option<&crate::env::Refuser>,
) -> Result<Vec<AnchoredWrite>> {
    if is_sloppy(payload) {
        let (cwd, payload, index) = (cwd.to_path_buf(), payload.to_owned(), index.cloned());
        tokio::task::spawn_blocking(move || prepare_sloppy(&cwd, &payload, index.as_ref())).await?
    } else {
        prepare_hashline(cwd, payload, store, index).await
    }
}

#[derive(Debug, Clone)]
enum Edit {
    InsertBefore {
        line: usize,
        text: String,
        replacement: bool,
    },
    InsertAfter {
        line: usize,
        text: String,
    },
    Delete {
        line: usize,
    },
    InsertBof {
        text: String,
    },
    InsertEof {
        text: String,
    },
}

// ── hashline: lowering + apply ──────────────────────────────────────────────

#[derive(Debug, Clone)]
enum FileOp {
    Rem,
    Mv(String),
}

fn block_unsupported() -> anyhow::Error {
    anyhow!(
        "block ops (N*) need a syntactic block resolver, which this build does not wire; \
         use an explicit `PUT N.=M:` / `CUT N.=M` range"
    )
}

fn bounds(line: usize, len: usize) -> Result<()> {
    if line < 1 || line > len {
        bail!("line {line} does not exist (file has {len} lines)");
    }
    Ok(())
}

fn lower_ops(ops: &[Op], lines: &[String]) -> Result<(Vec<Edit>, Option<FileOp>)> {
    let mut named: HashMap<String, Vec<String>> = HashMap::new();
    let mut anonymous: Option<Vec<String>> = None;
    let mut pending_anon_cuts = 0usize;
    let mut edits: Vec<Edit> = Vec::new();
    let mut file_op: Option<FileOp> = None;
    let line_count = lines.len();

    for op in ops {
        match op {
            Op::Rem => {
                if !edits.is_empty() {
                    bail!("REM deletes the whole file and cannot be combined with line ops");
                }
                if file_op.is_some() {
                    bail!("only one file-level op (REM or MV) per section");
                }
                file_op = Some(FileOp::Rem);
            }
            Op::Mv(dest) => {
                if file_op.is_some() {
                    bail!("only one file-level op (REM or MV) per section");
                }
                file_op = Some(FileOp::Mv(dest.clone()));
            }
            Op::Cut { target, register } => {
                let (start, end) = match target {
                    Target::Range { start, end } => (*start, *end),
                    _ => return Err(block_unsupported()),
                };
                if end < start {
                    bail!("CUT range {start}.={end} is inverted");
                }
                bounds(start, line_count)?;
                bounds(end, line_count)?;
                let captured = lines[start - 1..end].to_vec();
                match register {
                    Some(name) => {
                        named.insert(name.clone(), captured);
                    }
                    None => {
                        anonymous = Some(captured);
                        pending_anon_cuts += 1;
                    }
                }
                for line in start..=end {
                    edits.push(Edit::Delete { line });
                }
            }
            Op::Put {
                target,
                register,
                body,
                had_colon,
            } => match target {
                Target::Block | Target::BlockAfter => return Err(block_unsupported()),
                Target::Range { start, end } => {
                    bounds(*start, line_count)?;
                    bounds(*end, line_count)?;
                    if register.is_some() {
                        let pasted =
                            read_register(register, &named, &anonymous).ok_or_else(|| {
                                anyhow!(
                                    "register @{} is empty; nothing to paste",
                                    register.clone().unwrap_or_default()
                                )
                            })?;
                        for text in pasted {
                            edits.push(Edit::InsertBefore {
                                line: *start,
                                text,
                                replacement: true,
                            });
                        }
                    } else if body.is_empty() {
                        if !*had_colon {
                            bail!(
                                "PUT over a range needs a `:` and body rows, or `@name` to paste"
                            );
                        }
                    } else {
                        for text in body {
                            edits.push(Edit::InsertBefore {
                                line: *start,
                                text: text.clone(),
                                replacement: true,
                            });
                        }
                    }
                    for line in *start..=*end {
                        edits.push(Edit::Delete { line });
                    }
                }
                Target::Before { line } => {
                    // `<1` is the file head and is valid on an empty file.
                    if *line > 1 {
                        bounds_for_gap(*line, line_count)?;
                    }
                    gap_put(
                        &mut edits,
                        *line,
                        true,
                        register,
                        body,
                        *had_colon,
                        &named,
                        &mut anonymous,
                        &mut pending_anon_cuts,
                    )?;
                }
                Target::After { line } => {
                    bounds_for_gap(*line, line_count)?;
                    gap_put(
                        &mut edits,
                        *line,
                        false,
                        register,
                        body,
                        *had_colon,
                        &named,
                        &mut anonymous,
                        &mut pending_anon_cuts,
                    )?;
                }
                Target::Eof => {
                    if register.is_some() || (!*had_colon && body.is_empty()) {
                        let pasted =
                            read_register(register, &named, &anonymous).ok_or_else(|| {
                                anyhow!(
                                    "anonymous register is empty; a paste needs a preceding CUT"
                                )
                            })?;
                        for text in pasted {
                            edits.push(Edit::InsertEof { text });
                        }
                    } else if body.is_empty() {
                        bail!("PUT at end of file needs body rows");
                    } else {
                        for text in body {
                            edits.push(Edit::InsertEof { text: text.clone() });
                        }
                    }
                }
            },
        }
    }
    // A file-level op writes the original text (MV) or removes the file (REM), so a line op in the
    // same section would be dropped while the result claimed it applied.
    if file_op.is_some() && !edits.is_empty() {
        bail!("a file-level op (REM or MV) cannot be combined with line ops in one section");
    }
    Ok((edits, file_op))
}

fn bounds_for_gap(line: usize, len: usize) -> Result<()> {
    // `PUT >$` is Eof; a numeric gap anchor must name a real line.
    if line == 0 || line > len {
        bail!("line {line} does not exist (file has {len} lines)");
    }
    Ok(())
}

fn read_register(
    register: &Option<String>,
    named: &HashMap<String, Vec<String>>,
    anonymous: &Option<Vec<String>>,
) -> Option<Vec<String>> {
    match register {
        Some(name) => named.get(name).cloned(),
        None => anonymous.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn gap_put(
    edits: &mut Vec<Edit>,
    line: usize,
    before: bool,
    register: &Option<String>,
    body: &[String],
    had_colon: bool,
    named: &HashMap<String, Vec<String>>,
    anonymous: &mut Option<Vec<String>>,
    pending_anon_cuts: &mut usize,
) -> Result<()> {
    if register.is_some() || (!had_colon && body.is_empty()) {
        if register.is_none() && *pending_anon_cuts > 1 {
            bail!(
                "ambiguous anonymous paste: more than one unlabeled CUT since the last paste; label the CUT with @name"
            );
        }
        let pasted = read_register(register, named, anonymous)
            .ok_or_else(|| anyhow!("anonymous register is empty; a paste needs a preceding CUT"))?;
        if register.is_none() {
            *pending_anon_cuts = 0;
            *anonymous = None;
        }
        for text in pasted {
            edits.push(insert_at(line, before, text));
        }
        return Ok(());
    }
    if body.is_empty() {
        bail!(
            "PUT {} line {line} needs body rows",
            if before { "before" } else { "after" }
        );
    }
    for text in body {
        edits.push(insert_at(line, before, text.clone()));
    }
    Ok(())
}

fn insert_at(line: usize, before: bool, text: String) -> Edit {
    if before {
        if line == 1 {
            return Edit::InsertBof { text };
        }
        Edit::InsertBefore {
            line,
            text,
            replacement: false,
        }
    } else {
        Edit::InsertAfter { line, text }
    }
}

fn apply_edits(lines: Vec<String>, edits: &[Edit]) -> Vec<String> {
    let mut bof: Vec<String> = Vec::new();
    let mut eof: Vec<String> = Vec::new();
    let mut by_line: BTreeMap<usize, Vec<&Edit>> = BTreeMap::new();
    for edit in edits {
        match edit {
            Edit::InsertBof { text } => bof.push(text.clone()),
            Edit::InsertEof { text } => eof.push(text.clone()),
            Edit::InsertBefore { line, .. }
            | Edit::InsertAfter { line, .. }
            | Edit::Delete { line } => by_line.entry(*line).or_default().push(edit),
        }
    }
    let mut out = lines;
    for (line, group) in by_line.iter().rev() {
        let idx = line - 1;
        if idx >= out.len() {
            continue;
        }
        let mut before = Vec::new();
        let mut replacement = Vec::new();
        let mut after = Vec::new();
        let mut delete = false;
        for edit in group {
            match edit {
                Edit::InsertBefore {
                    text,
                    replacement: is_replacement,
                    ..
                } => {
                    if *is_replacement {
                        replacement.push(text.clone());
                    } else {
                        before.push(text.clone());
                    }
                }
                Edit::InsertAfter { text, .. } => after.push(text.clone()),
                Edit::Delete { .. } => delete = true,
                _ => {}
            }
        }
        let current = out[idx].clone();
        let mut rebuilt = Vec::new();
        rebuilt.extend(before);
        rebuilt.extend(replacement);
        if !delete {
            rebuilt.push(current);
        }
        rebuilt.extend(after);
        out.splice(idx..idx + 1, rebuilt);
    }
    let mut final_lines = Vec::new();
    final_lines.extend(bof);
    final_lines.extend(out);
    final_lines.extend(eof);
    final_lines
}

fn split_file_text(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    if trailing_newline && !lines.is_empty() {
        lines.pop();
    }
    (lines, trailing_newline)
}

fn join_file_text(lines: &[String], trailing_newline: bool) -> String {
    let mut text = lines.join("\n");
    if trailing_newline && !text.is_empty() {
        text.push('\n');
    }
    text
}

fn anchor_lines(edits: &[Edit]) -> Vec<usize> {
    let mut lines: Vec<usize> = edits
        .iter()
        .filter_map(|edit| match edit {
            Edit::InsertBefore { line, .. }
            | Edit::InsertAfter { line, .. }
            | Edit::Delete { line } => Some(*line),
            _ => None,
        })
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

/// The whole-file text the section tag fingerprints: BOM dropped, line endings LF.
pub(crate) fn normalize_live(raw: &str) -> String {
    normalize_to_lf(raw.strip_prefix('\u{FEFF}').unwrap_or(raw))
}

/// Refuse an anchored edit whose section tag does not name the live content. Checked before any
/// hunk is lowered, so a stale tag is refused on the tag alone and never masked by a bounds error
/// from applying the hunk to the moved file.
fn validate_live_tag(display_path: &str, section_tag: &str, live_normalized: &str) -> Result<()> {
    let live_tag = SnapshotStore::tag_of(live_normalized);
    if live_tag == section_tag {
        return Ok(());
    }
    bail!(
        "edit {display_path}: stale tag #{section_tag}; the file's current content tag is #{live_tag}. \
         Re-read {display_path} and re-author the hunk against the fresh [path#TAG]."
    )
}

fn scan_delimiters(text: &str) -> Option<(char, usize)> {
    let chars: Vec<char> = text.chars().collect();
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut line = 1;
    let mut index = 0;
    let mut state = 0; // 0=code, 1=string, 2=char, 3=line comment, 4=block comment
    let mut escaped = false;

    while index < chars.len() {
        let ch = chars[index];
        let next = chars.get(index + 1).copied();
        if ch == '\n' {
            line += 1;
        }
        match state {
            1 | 2 => {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if (state == 1 && ch == '"') || (state == 2 && ch == '\'') {
                    state = 0;
                }
            }
            3 => {
                if ch == '\n' {
                    state = 0;
                }
            }
            4 => {
                if ch == '*' && next == Some('/') {
                    state = 0;
                    index += 1;
                }
            }
            _ => match (ch, next) {
                ('/', Some('/')) => {
                    state = 3;
                    index += 1;
                }
                ('/', Some('*')) => {
                    state = 4;
                    index += 1;
                }
                ('"', _) => state = 1,
                ('\'', _) => {
                    // Only enter char mode when this is a quoted character, not a lifetime.
                    let mut end = index + 1;
                    if chars.get(end) == Some(&'\\') {
                        end += 2;
                    } else {
                        end += 1;
                    }
                    if chars.get(end) == Some(&'\'') {
                        state = 2;
                    }
                }
                ('(', _) | ('{', _) | ('[', _) => stack.push((ch, line)),
                (')', _) | ('}', _) | (']', _) => {
                    let expected = match ch {
                        ')' => '(',
                        '}' => '{',
                        _ => '[',
                    };
                    if stack.last().map(|(open, _)| *open) != Some(expected) {
                        return Some((ch, line));
                    }
                    stack.pop();
                }
                _ => {}
            },
        }
        index += 1;
    }

    stack.first().map(|(open, open_line)| (*open, *open_line))
}

fn syntax_warning(path: &str, before: &str, after: &str) -> Option<String> {
    if !path.ends_with(".rs") || scan_delimiters(before).is_some() {
        return None;
    }
    scan_delimiters(after)
        .map(|(delim, line)| format!("syntax: unbalanced {delim} after edit near line {line}"))
}

fn display_path(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).display().to_string()
}

/// Refuses a section that names the session index: reading it drops the daemon's locks on it.
fn refuse_index(index: Option<&crate::env::Refuser>, path: &Path, display: &str) -> Result<()> {
    if crate::env::holds(index, path) {
        bail!("`{display}` is the session index database; no tool reads or edits it");
    }
    Ok(())
}

fn read_utf8(path: &Path, display: &str) -> Result<String> {
    let bytes = std::fs::read(path)?;
    String::from_utf8(bytes).map_err(|e| anyhow!("invalid utf-8 in {display}: {e}"))
}

async fn prepare_hashline(
    cwd: &Path,
    input: &str,
    store: &SnapshotStore,
    index: Option<&crate::env::Refuser>,
) -> Result<Vec<AnchoredWrite>> {
    let sections = parse_hashline(input)?;
    let mut claimed: HashSet<PathBuf> = HashSet::new();
    let mut writes = Vec::with_capacity(sections.len());
    for section in &sections {
        crate::addr::refuse_write(&section.path)?;
        let path = resolve_to_cwd(&section.path, cwd)?;
        if !claimed.insert(path.clone()) {
            bail!(
                "multiple sections resolve to the same path: {}",
                display_path(cwd, &path)
            );
        }
        refuse_index(index, &path, &section.path)?;
        let (file, display, tag) = (path.clone(), section.path.clone(), section.tag.clone());
        let normalized = tokio::task::spawn_blocking(move || -> Result<String> {
            let normalized = normalize_live(&read_utf8(&file, &display)?);
            validate_live_tag(&display, &tag, &normalized)?;
            Ok(normalized)
        })
        .await??;
        let (lines, trailing_newline) = split_file_text(&normalized);
        let (edits, file_op) = lower_ops(&section.ops, &lines)?;
        store
            .check_seen(&path, &section.tag, &anchor_lines(&edits))
            .await?;
        let (action, new_text) = match file_op {
            None => {
                let edited = apply_edits(lines, &edits);
                (FileAction::Write, join_file_text(&edited, trailing_newline))
            }
            Some(FileOp::Rem) => (FileAction::Remove, String::new()),
            Some(FileOp::Mv(dest)) => {
                crate::addr::refuse_write(&dest)?;
                (
                    FileAction::Move(resolve_to_cwd(&dest, cwd)?),
                    join_file_text(&lines, trailing_newline),
                )
            }
        };
        let warning = if matches!(action, FileAction::Write) {
            syntax_warning(&section.path, &normalized, &new_text)
        } else {
            None
        };
        writes.push(AnchoredWrite {
            path,
            validated: normalized,
            new_text,
            ops: section.ops.len(),
            warning,
            action,
        });
    }
    // A move onto its own file would write it and then delete it, and a move onto a file another
    // section writes, or onto another section's move destination, would have its text overwritten
    // after the fact.
    for write in &writes {
        let FileAction::Move(dest) = &write.action else {
            continue;
        };
        if same_file(dest, &write.path) {
            bail!("MV destination {} is the file being moved", dest.display());
        }
        if let Some(other) = writes
            .iter()
            .find(|other| other.path != write.path && same_file(dest, &other.path))
        {
            bail!(
                "MV destination {} is also written by the payload",
                display_path(cwd, &other.path)
            );
        }
        let shared = writes.iter().any(|other| {
            other.path != write.path
                && matches!(&other.action, FileAction::Move(other_dest) if same_file(dest, other_dest))
        });
        if shared {
            bail!(
                "MV destination {} is also written by the payload",
                display_path(cwd, dest)
            );
        }
    }
    Ok(writes)
}

/// Whether two paths name one file on disk. Both must exist for the comparison to see through a
/// case-insensitive volume, which is how a case-only rename reaches the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn prepare_sloppy(
    cwd: &Path,
    input: &str,
    index: Option<&crate::env::Refuser>,
) -> Result<Vec<AnchoredWrite>> {
    let sections = parse_sloppy(input)?;
    let mut claimed: HashSet<PathBuf> = HashSet::new();
    let mut writes = Vec::new();
    for section in &sections {
        if section.pairs.is_empty() {
            continue;
        }
        crate::addr::refuse_write(&section.path)?;
        let path = resolve_to_cwd(&section.path, cwd)?;
        if !claimed.insert(path.clone()) {
            bail!(
                "multiple sections resolve to the same path: {}",
                display_path(cwd, &path)
            );
        }
        refuse_index(index, &path, &section.path)?;
        let raw = read_utf8(&path, &section.path)?;
        let validated = normalize_live(&raw);
        let mut text = validated.clone();
        for (find, put) in &section.pairs {
            text = apply_sloppy_pair(&text, find, put, section.all)?;
        }
        writes.push(AnchoredWrite {
            path,
            validated,
            new_text: text,
            ops: section.pairs.len(),
            warning: None,
            action: FileAction::Write,
        });
    }
    if writes.is_empty() {
        bail!("sloppy payload contained no FIND/PUT pairs");
    }
    Ok(writes)
}

const GAP: char = '\u{2026}';

/// One FIND/PUT pair. `…` in FIND captures; `…` in PUT re-emits captures.
fn apply_sloppy_pair(content: &str, find: &str, put: &str, all: bool) -> Result<String> {
    if !find.contains(GAP) {
        let count = content.matches(find).count();
        if count == 0 {
            bail!(
                "sloppy FIND did not match:\n{find}\nRe-read the file and copy the block byte-for-byte."
            );
        }
        if !all && count != 1 {
            bail!(
                "sloppy FIND matched {count} times; include more context to make it unique (or pass all)"
            );
        }
        return Ok(if all {
            content.replace(find, put)
        } else {
            content.replacen(find, put, 1)
        });
    }

    let segments: Vec<&str> = find.split(GAP).collect();
    let mut captures: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut start: Option<usize> = None;
    let mut end = 0usize;
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() {
            if index == 0 {
                captures.push(String::new());
            }
            continue;
        }
        let Some(found) = content[cursor..].find(segment) else {
            bail!(
                "sloppy FIND segment {segment:?} was not found; re-read the file and re-author the pair."
            );
        };
        let at = cursor + found;
        if index == 0 {
            start = Some(at);
        } else {
            captures.push(content[cursor..at].to_string());
        }
        cursor = at + segment.len();
        end = cursor;
    }
    let Some(start) = start else {
        bail!("sloppy FIND is empty");
    };
    if find.ends_with(GAP) {
        captures.push(content[end..].to_string());
        end = content.len();
    }
    let replacement = render_put(put, &captures);
    let mut out = content.to_string();
    out.replace_range(start..end, &replacement);
    Ok(out)
}

fn render_put(put: &str, captures: &[String]) -> String {
    if !put.contains(GAP) {
        return put.to_string();
    }
    let segments: Vec<&str> = put.split(GAP).collect();
    let mut out = String::new();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0
            && let Some(capture) = captures.get(index - 1)
        {
            out.push_str(capture);
        }
        out.push_str(segment);
    }
    out
}
