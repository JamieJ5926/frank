//! The edit tool: one file, changed by exact-text replacements, a unified patch, or an anchored
//! payload. Port of a reference harness's edit tool at a pinned commit.
//!
//! Port: `prepareEditArguments` as `prepare_edit_arguments`, run through the `prepare_arguments`
//! hook before schema validation. It folds a JSON-string `edits` and a single edit object into
//! the `edits` list, as pi does. The edits array is the only form of replacement the tool takes.
//! Source: earlier Frank crates/frank_file_tools/src/write_port.rs at b134a9536, lines 150-217
//! (`Patch`, `apply_patch`); the hunk-context check and overlap refusal are added on top of it.
//! Cut: the `Error code: X` prefix on access failures. Rust's io error message is used instead.
//! Cut: `constrainedSampling` and the TUI renderers. Neither has a place in `Tool` yet.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::edit_anchor::{self, AnchoredWrite, FileAction};
use crate::edit_diff::{
    Edit, HintLimits, apply_edits_to_normalized_content, generate_diff_string,
    generate_unified_patch, loose_line, normalize_to_lf, restore_untouched_line_endings,
};
use crate::snapshot::{Session, SnapshotStore};
use frank_fmt::truncate::ToolLimits;
use frank_fs::path_utils::resolve_to_cwd;
use frank_machine::host::bash_config::BashConfig;
use frank_machine::host::{HostBinding, ToolHost};
use crate::env::SandboxPolicy;
use frank_sandbox::Sandbox;
use frank_settings::tool_tuning::ReadToolSettings;
use frank_tool_api::file_mutation_queue::{throw_if_cancelled, with_file_mutation_queue};
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("edit");

use frank_tool_api::api::{Card, CardBody, ReadScope, ToolDefinition};

use crate::env::{Entry, Env};

pub const ENTRY: Entry = Entry {
    name: NAME,
    build,
    read_only: false,
    card: Card {
        body: Some(card_body),
        ..Card::NONE
    },
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(
            EditTool::new(
                &env.config.hosts.binding(NAME),
                env.limits,
                env.scratch_dir,
                env.text.common.aborted.clone(),
                env.sandbox,
                &env.config.tools.read,
                &env.config.bash,
                Arc::clone(&env.host.read_scope),
                env.host.services.session.clone(),
            )
            .with_index(crate::env::refuser(env.host)),
        ),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str = "Make precise file edits with exact text replacement";

const DESCRIPTION: &str = "Edit a file: `path` with exactly one of `edits` (exact-text replacements), `patch` (unified diff) or `anchor`.";

#[derive(Deserialize)]
struct Args {
    path: Option<String>,
    edits: Option<Vec<Edit>>,
    patch: Option<String>,
    anchor: Option<String>,
    input: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Details {
    /// Display-oriented diff of the changes made.
    diff: String,
    /// Standard unified patch of the changes made.
    patch: String,
    /// Line number of the first change in the new file, for editor navigation.
    #[serde(skip_serializing_if = "Option::is_none")]
    first_changed_line: Option<usize>,
    /// Tag of the file's text as it was before the edit, from the snapshot store.
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<String>,
    /// How many `edits` entries the call applied, for the card's header note.
    #[serde(skip_serializing_if = "Option::is_none")]
    edits: Option<usize>,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Relative or absolute. Required with `edits` and `patch`."
            },
            "edits": {
                "type": "array",
                "description": "Replacements. See `docs://docs/tools.md#edit`.",
                "items": {
                    "type": "object",
                    "properties": {
                        "oldText": {
                            "type": "string",
                            "description": "Exact text to replace, unique in the original file and not overlapping another edit."
                        },
                        "newText": {
                            "type": "string"
                        }
                    },
                    "required": ["oldText", "newText"]
                }
            },
            "patch": {
                "type": "string",
                "description": "Unified diff of this file."
            },
            "anchor": {
                "type": "string",
                "description": "Anchored payload from read or snapshot output."
            }
        }
    })
}

/// pi's `splitBom`: the leading byte order mark, if any, and the text after it.
fn split_bom(content: &str) -> (&str, &str) {
    match content.strip_prefix('\u{FEFF}') {
        Some(text) => ("\u{FEFF}", text),
        None => ("", content),
    }
}

/// pi's `prepareEditArguments` (edit.ts:103-134). Some models send `edits` as a JSON string or as
/// one edit object; either is normalized into the `edits` list.
pub fn prepare_edit_arguments(mut args: JsonObject) -> JsonObject {
    if let Some(edits) = args.remove("edits").map(normalize_edits) {
        args.insert("edits".to_owned(), edits);
    }
    args
}

/// A JSON-string `edits` is parsed when it holds a list or one edit, and kept as it was otherwise.
/// A lone edit object is wrapped in a list.
fn normalize_edits(edits: Value) -> Value {
    match edits {
        Value::String(text) => match serde_json::from_str::<Value>(&text) {
            Ok(parsed @ Value::Array(_)) => parsed,
            Ok(parsed) if is_single_edit(&parsed) => Value::Array(vec![parsed]),
            _ => Value::String(text),
        },
        edit if is_single_edit(&edit) => Value::Array(vec![edit]),
        other => other,
    }
}

fn is_single_edit(value: &Value) -> bool {
    value.get("oldText").is_some_and(Value::is_string)
        && value.get("newText").is_some_and(Value::is_string)
}

/// The card body: the `diff` of the result's details, which the painter colours. pi draws the
/// same field as the card body (`modes/interactive/components/diff.ts:renderDiff`).
pub fn card_body(details: Option<&Value>) -> Option<CardBody> {
    let diff = details?.get("diff")?.as_str()?;
    Some(CardBody::Diff(diff.to_owned()))
}

/// One unified-diff hunk: its stated old start line (1-based; for an insertion, the line it
/// follows), or `None` when its header states no line range, its old and new lines, and whether
/// each side ends without a newline.
struct Hunk<'a> {
    start: Option<usize>,
    old: Vec<&'a str>,
    /// Each new line, with its index in `old` when it is a context line.
    new: Vec<(&'a str, Option<usize>)>,
    old_unterminated: bool,
    new_unterminated: bool,
}

impl<'a> Hunk<'a> {
    /// Takes one row of hunk `number`. `sides` is which sides (old, new) the latest line row is on.
    fn push_row(&mut self, row: &'a str, sides: &mut (bool, bool), number: usize) -> Result<()> {
        match row.chars().next() {
            Some('-') => {
                self.old.push(&row[1..]);
                *sides = (true, false);
            }
            Some('+') => {
                self.new.push((&row[1..], None));
                *sides = (false, true);
            }
            Some(' ') | None => {
                let line = row.get(1..).unwrap_or("");
                self.new.push((line, Some(self.old.len())));
                self.old.push(line);
                *sides = (true, true);
            }
            Some('\\') => self.mark_unterminated(*sides),
            Some(_) => bail!("patch hunk {number} has a bad row: {row}"),
        }
        Ok(())
    }

    /// Applies a `\ No newline at end of file` row to the sides the row before it was on.
    fn mark_unterminated(&mut self, (old, new): (bool, bool)) {
        self.old_unterminated |= old;
        self.new_unterminated |= new;
    }
}

/// `-start,count` or `+start,count` from a hunk header; a bare `start` means a count of one.
fn parse_range(token: Option<&str>, sign: char) -> Option<(usize, usize)> {
    let body = token?.strip_prefix(sign)?;
    match body.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((body.parse().ok()?, 1)),
    }
}

/// Whether `line` opens a hunk.
fn is_hunk_header(line: &str) -> bool {
    line == "@@" || line.starts_with("@@ ")
}

/// The git and `*** ` wrapper lines that may sit outside a hunk. `---`/`+++` file headers are
/// matched as a pair by [`parse_patch`].
fn is_patch_header(line: &str) -> bool {
    const PREFIXES: [&str; 13] = [
        "diff ",
        "index ",
        "old mode ",
        "new mode ",
        "new file mode ",
        "deleted file mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "*** Update File:",
    ];
    matches!(
        line,
        "*** Begin Patch" | "*** End Patch" | "*** End of File"
    ) || PREFIXES.iter().any(|prefix| line.starts_with(prefix))
}

/// Splits a unified diff into hunks, refusing every line that would be dropped. Outside a hunk
/// only blank lines, `---`, a `---`/`+++` header pair, [`is_patch_header`] lines and the
/// signature `git format-patch` ends with may stand. Before the first hunk, prose may too, but no
/// `-`, `+` or unknown `*** ` line. A second `*** Update File:` is refused. A hunk starts at a line
/// that is `@@` or starts `@@ `. When the header states a line range (`@@ -` and a digit), the
/// hunk takes exactly the row counts it states, so `---`/`+++` headers are never read as rows.
/// Any other header is unnumbered and its text is ignored: the hunk takes rows up to the next
/// header, a `*** ` line or the end of the text, without the empty rows at its end.
fn parse_patch(text: &str) -> Result<Vec<Hunk<'_>>> {
    if !text.lines().any(is_hunk_header) {
        bail!("patch contains no hunks");
    }
    let mut rows = text.lines().zip(1_usize..).peekable();
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    let mut updates_a_file = false;
    let mut after_old_header = false;
    while let Some((line, at)) = rows.next() {
        let new_header = std::mem::take(&mut after_old_header) && line.starts_with("+++ ");
        if !is_hunk_header(line) {
            if line.starts_with("*** Update File:") && std::mem::replace(&mut updates_a_file, true)
            {
                bail!("patch line {at} starts a second file; send one patch per file: {line}");
            }
            after_old_header = line.starts_with("--- ")
                && rows
                    .peek()
                    .is_some_and(|(next, _)| next.starts_with("+++ "));
            if after_old_header
                || new_header
                || line == "---"
                || line.trim().is_empty()
                || is_patch_header(line)
            {
                continue;
            }
            if hunks.is_empty() {
                if line.starts_with(['-', '+']) || line.starts_with("*** ") {
                    bail!("patch line {at} is before the first hunk header: {line}");
                }
                continue;
            }
            // `git format-patch` ends with `-- ` and its version.
            if line == "-- " && rows.clone().filter(|(row, _)| !row.is_empty()).count() <= 1 {
                break;
            }
            bail!("patch line {at} is outside every hunk: {line}");
        }
        let header = line.strip_prefix("@@ ").unwrap_or("");
        let number = hunks.len() + 1;
        let mut tokens = header.split_whitespace();
        let first = tokens.next();
        let numbered = first
            .and_then(|token| token.strip_prefix('-'))
            .is_some_and(|range| range.starts_with(|c: char| c.is_ascii_digit()));
        let mut hunk = Hunk {
            start: None,
            old: Vec::new(),
            new: Vec::new(),
            old_unterminated: false,
            new_unterminated: false,
        };
        let mut sides = (false, false);
        if numbered {
            let (Some((start, old_count)), Some((_, new_count))) =
                (parse_range(first, '-'), parse_range(tokens.next(), '+'))
            else {
                bail!("patch hunk {number} has a malformed header: {line}");
            };
            hunk.start = Some(start);
            while hunk.old.len() < old_count || hunk.new.len() < new_count {
                let Some((row, _)) = rows.next() else {
                    bail!("patch hunk {number} ends before its header counts are met");
                };
                hunk.push_row(row, &mut sides, number)?;
            }
            // The marker for the last line follows the row that meets the header counts.
            if rows.next_if(|(row, _)| row.starts_with('\\')).is_some() {
                hunk.mark_unterminated(sides);
            }
            if hunk.old.len() != old_count || hunk.new.len() != new_count {
                bail!("patch hunk {number} has more rows than its header counts");
            }
        } else {
            // Empty rows count only when another row follows them.
            let mut empty = 0;
            while let Some((row, _)) =
                rows.next_if(|(row, _)| !is_hunk_header(row) && !row.starts_with("*** "))
            {
                if row.is_empty() {
                    empty += 1;
                    continue;
                }
                for _ in 0..empty {
                    hunk.push_row("", &mut sides, number)?;
                }
                empty = 0;
                hunk.push_row(row, &mut sides, number)?;
            }
            if hunk.old.is_empty() && hunk.new.is_empty() {
                bail!("patch hunk {number} has no rows");
            }
        }
        hunks.push(hunk);
    }
    Ok(hunks)
}

/// Where hunk `number`, which states no line, goes: the one place whole lines of the file equal
/// its old lines, else the one place they do under loose matching. `loose` holds the file's
/// loose lines once some hunk has needed them.
fn find_place(
    lines: &[&str],
    old: &[&str],
    loose: &mut Option<Vec<String>>,
    number: usize,
    path: &str,
) -> Result<usize> {
    let mut places: Vec<usize> = (0..=lines.len())
        .filter(|&at| lines[at..].starts_with(old))
        .collect();
    if places.is_empty() {
        let loose =
            loose.get_or_insert_with(|| lines.iter().map(|line| loose_line(line)).collect());
        let old: Vec<String> = old.iter().map(|line| loose_line(line)).collect();
        places = (0..=loose.len())
            .filter(|&at| loose[at..].starts_with(&old))
            .collect();
    }
    match places[..] {
        [place] => Ok(place),
        [] => bail!(
            "patch hunk {number} does not match any lines of {path}; re-read {path} and regenerate the patch"
        ),
        _ => bail!(
            "Found {} places in {path} matching patch hunk {number}. The text must be unique. Please provide more context to make it unique.",
            places.len()
        ),
    }
}

/// Applies `hunks` to LF-normalized `content`. A numbered hunk's old lines must sit exactly at
/// its stated start; one that does not match is refused, not searched for elsewhere. An
/// unnumbered hunk is placed by [`find_place`]. Context lines keep the file's own text.
fn apply_patch(content: &str, hunks: &[Hunk<'_>], path: &str) -> Result<String> {
    let trailing = content.ends_with('\n');
    let mut lines: Vec<&str> = if content.is_empty() {
        Vec::new()
    } else {
        content.split('\n').collect()
    };
    if trailing {
        lines.pop();
    }

    let mut placed: Vec<(usize, &Hunk)> = Vec::with_capacity(hunks.len());
    let mut loose = None;
    for (position, hunk) in hunks.iter().enumerate() {
        let number = position + 1;
        let count = hunk.old.len();
        let Some(start) = hunk.start else {
            let index = find_place(&lines, &hunk.old, &mut loose, number, path)?;
            placed.push((index, hunk));
            continue;
        };
        if count > 0 && start == 0 {
            bail!("bad patch range 0-{}", count - 1);
        }
        let index = if count == 0 { start } else { start - 1 };
        if index + count > lines.len() {
            let end = if count == 0 { start } else { start + count - 1 };
            bail!(
                "patch range {start}-{end} past end of file ({} lines)",
                lines.len()
            );
        }
        if lines[index..index + count] != hunk.old[..] {
            bail!(
                "patch hunk {number} does not match at line {start}; re-read {path} and regenerate the patch"
            );
        }
        placed.push((index, hunk));
    }

    placed.sort_by_key(|(index, _)| *index);
    for pair in placed.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        if after.0 == before.0 || after.0 < before.0 + before.1.old.len() {
            bail!(
                "patch hunks overlap at line {}; merge them into one hunk",
                after.1.start.unwrap_or(after.0 + 1)
            );
        }
    }

    // Only the hunk that reaches the end of the file says how the file ends.
    let (old_marked, new_marked) = placed
        .last()
        .filter(|(index, hunk)| index + hunk.old.len() == lines.len())
        .map_or((false, false), |(_, hunk)| {
            (hunk.old_unterminated, hunk.new_unterminated)
        });
    let newline = match (old_marked, new_marked) {
        (true, false) => true,
        (false, true) => false,
        _ if content.is_empty() => !new_marked,
        _ => trailing,
    };

    for (index, hunk) in placed.iter().rev() {
        let new: Vec<&str> = hunk
            .new
            .iter()
            .map(|&(line, context)| context.map_or(line, |at| lines[*index + at]))
            .collect();
        lines.splice(*index..*index + hunk.old.len(), new);
    }
    let mut joined = lines.join("\n");
    if newline && !lines.is_empty() {
        joined.push('\n');
    }
    if joined == content {
        bail!("patch makes no change to {path}; re-read the file and regenerate the patch");
    }
    Ok(joined)
}

#[derive(Clone)]
pub struct EditTool {
    /// The host this edit lands on, and the directory a relative path resolves under.
    host: HostBinding,
    context_lines: usize,
    snapshots: SnapshotStore,
    definition: Tool,
    /// The text a cancelled edit fails with, from the text table.
    aborted: String,
    /// Refuses a write outside the working directory.
    sandbox: Sandbox,
    /// The paths outside the cwd `read` may open, and so the ones a failed edit may show.
    read_scope: Arc<ReadScope>,
    /// How much of the file a not-found error shows.
    hint: HintLimits,
    /// The session index, which no edit names. `None` for a host in a process that opens no index.
    index: Option<crate::env::Refuser>,
}

impl EditTool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: &HostBinding,
        limits: ToolLimits,
        scratch_dir: &Path,
        aborted: String,
        sandbox: &Sandbox,
        read: &ReadToolSettings,
        bash: &BashConfig,
        read_scope: Arc<ReadScope>,
        session: Session,
    ) -> Self {
        Self {
            host: host.clone(),
            context_lines: limits.diff_context_lines,
            snapshots: SnapshotStore::new(scratch_dir, read, bash, session),
            definition: Tool {
                name: "edit".to_owned(),
                description: DESCRIPTION.to_owned(),
                parameters: parameters(),
            },
            aborted,
            sandbox: sandbox.clone(),
            read_scope,
            hint: HintLimits {
                max_lines: read.edit_hint_lines.min(limits.max_lines),
                max_bytes: limits.max_bytes,
                max_line_width: read.max_line_width,
            },
            index: None,
        }
    }

    /// The session index an edit refuses to name.
    pub fn with_index(mut self, index: Option<crate::env::Refuser>) -> Self {
        self.index = index;
        self
    }

    /// What a not-found error may show of `path`: `None` when `read` would not open it, so a
    /// failed edit never shows text the model cannot read. The read scope describes this machine,
    /// so it only judges a local path.
    fn hint_limits(&self, path: &str, absolute: &Path) -> Option<HintLimits> {
        self.host
            .check_read(&SandboxPolicy(&self.sandbox), path)
            .ok()?;
        if self.host.is_local() {
            self.read_scope.admit(absolute, self.host.cwd()).ok()?;
        }
        Some(self.hint)
    }

    async fn run(
        &self,
        call_id: &str,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let sandbox = self.sandbox.for_call(call_id);
        let Args {
            path,
            edits,
            patch,
            anchor,
            input,
        } = Args::deserialize(args)?;
        // A blank patch, anchor or input is absent: models send "" beside `edits`.
        let blank_as_absent = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
        let (patch, anchor, input) = (
            blank_as_absent(patch),
            blank_as_absent(anchor),
            blank_as_absent(input),
        );
        match (edits, patch, anchor, input) {
            (Some(edits), None, None, None) => {
                let path = required_path(path)?;
                if edits.is_empty() {
                    bail!(
                        "Edit tool input is invalid. edits must contain at least one replacement."
                    );
                }
                let absolute = resolve_to_cwd(&path, self.host.cwd())?;
                let count = edits.len();
                let mut details = self
                    .rewrite(&path, &absolute, &sandbox, cancel, |text| {
                        apply_edits_to_normalized_content(text, &edits, &path, || {
                            self.hint_limits(&path, &absolute)
                        })
                    })
                    .await?;
                details.edits = Some(count);
                Ok(result(
                    format!("Successfully replaced {count} block(s) in {path}."),
                    Some(serde_json::to_value(details)?),
                ))
            }
            (None, Some(patch), None, None) => {
                let path = required_path(path)?;
                let hunks = parse_patch(&patch)?;
                let absolute = resolve_to_cwd(&path, self.host.cwd())?;
                let count = hunks.len();
                let details = self
                    .rewrite(&path, &absolute, &sandbox, cancel, |text| {
                        apply_patch(text, &hunks, &path)
                    })
                    .await?;
                Ok(result(
                    format!("Applied {count} hunk(s) to {path}."),
                    Some(serde_json::to_value(details)?),
                ))
            }
            (None, None, Some(payload), None) | (None, None, None, Some(payload)) => {
                self.run_anchor(&payload, &sandbox, cancel).await
            }
            (None, None, None, None) => bail!(
                "Edit tool input is missing: send path with edits, a list of {{oldText, newText}} objects, for example {{\"path\":\"src/main.rs\",\"edits\":[{{\"oldText\":\"let x = 1;\",\"newText\":\"let x = 2;\"}}]}}. patch, anchor or input may be sent alone instead."
            ),
            _ => bail!("Edit tool input is invalid: send one of edits, patch, anchor or input."),
        }
    }

    /// Reads `absolute`, applies `apply` to its LF-normalized text, and writes it back with the
    /// file's own BOM. Each line the edit did not change keeps the line ending it had. The pre-edit
    /// text is recorded in the snapshot store first.
    async fn rewrite(
        &self,
        path: &str,
        absolute: &Path,
        sandbox: &Sandbox,
        cancel: &CancellationToken,
        apply: impl FnOnce(&str) -> Result<String>,
    ) -> Result<Details> {
        crate::addr::refuse_write(path)?;
        self.host.check_write(&SandboxPolicy(sandbox), path)?;
        if crate::env::holds(self.index.as_ref(), absolute) {
            bail!("`{path}` is the session index database; no tool reads or edits it");
        }
        with_file_mutation_queue(absolute, async move {
            throw_if_cancelled(cancel, &self.aborted)?;

            let bytes = match self.host.host().read_file(absolute).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    throw_if_cancelled(cancel, &self.aborted)?;
                    bail!("Could not edit file: {path}. {error}.");
                }
            };
            let text = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(_) => bail!("Could not edit file: {path}. The file is not valid UTF-8, so this edit would replace those bytes with U+FFFD. The file was not changed. Convert it to UTF-8, then edit that file."),
            };
            throw_if_cancelled(cancel, &self.aborted)?;

            // The model does not repeat an invisible BOM in oldText, so match without it.
            let (bom, content) = split_bom(text);
            let normalized = normalize_to_lf(content);
            let snapshot = self.snapshots.record(absolute, text).await?;
            let new_content = apply(&normalized)?;
            throw_if_cancelled(cancel, &self.aborted)?;

            let final_content = format!(
                "{bom}{}",
                restore_untouched_line_endings(content, &new_content)
            );
            self.host
                .host()
                .write_file(absolute, final_content.as_bytes())
                .await?;
            // The bytes are on disk; a failed note only costs one more read before a later write.
            let _ = self.snapshots.note_written(absolute, &final_content).await;
            throw_if_cancelled(cancel, &self.aborted)?;

            let display = generate_diff_string(&normalized, &new_content, self.context_lines);
            let patch = generate_unified_patch(path, &normalized, &new_content, self.context_lines);
            Ok(Details {
                diff: display.diff,
                edits: None,
                patch,
                first_changed_line: display.first_changed_line,
                snapshot: Some(snapshot),
            })
        })
        .await
    }

    /// Applies an anchored payload. Its paths come from the payload, so the `path` argument is
    /// not read here. A failure or cancellation on any file puts back the files already changed,
    /// so the call changes every file or none. The writes run as a local task of their own: the
    /// agent loop drops a cancelled call without polling it again, and a dropped call would stop
    /// between two files with nothing put back.
    async fn run_anchor(
        &self,
        payload: &str,
        sandbox: &Sandbox,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        throw_if_cancelled(cancel, &self.aborted)?;
        let writes =
            edit_anchor::prepare(self.host.cwd(), payload, &self.snapshots, self.index.as_ref())
                .await?;
        let store = self.snapshots.clone();
        for write in &writes {
            self.host
                .check_write(&SandboxPolicy(sandbox), &write.path.to_string_lossy())?;
            if let FileAction::Move(dest) = &write.action {
                self.host
                    .check_write(&SandboxPolicy(sandbox), &dest.to_string_lossy())?;
            }
            if crate::env::holds(self.index.as_ref(), &write.path)
                || matches!(&write.action, FileAction::Move(dest) if crate::env::holds(self.index.as_ref(), dest))
            {
                bail!(
                    "`{}` is the session index database; no tool reads or edits it",
                    write.path.display()
                );
            }
        }
        let tool = self.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_local(async move { tool.apply_all(&store, &writes, &cancel).await })
            .await
            .map_err(|error| anyhow!("edit: the task that writes the files failed: {error}"))?
    }

    /// Writes every section in payload order, and puts back what it wrote when one fails.
    async fn apply_all(
        &self,
        store: &SnapshotStore,
        writes: &[AnchoredWrite],
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let mut report = Vec::new();
        let mut journal = Vec::new();
        let applied: Result<()> = async {
            for write in writes {
                throw_if_cancelled(cancel, &self.aborted)?;
                self.apply_anchored(store, write, cancel, &mut journal)
                    .await?;
                report.push(format!(
                    "edited {} ({} ops)",
                    write.path.display(),
                    write.ops
                ));
                report.extend(write.warning.clone());
            }
            Ok(())
        }
        .await;
        if let Err(error) = applied {
            return Err(self.roll_back(error, journal).await);
        }
        Ok(result(report.join("\n"), None))
    }

    async fn apply_anchored(
        &self,
        store: &SnapshotStore,
        write: &AnchoredWrite,
        cancel: &CancellationToken,
        journal: &mut Vec<Undo>,
    ) -> Result<()> {
        match &write.action {
            FileAction::Write => {
                self.put(
                    store,
                    &write.path,
                    &write.new_text,
                    Some(&write.validated),
                    cancel,
                    journal,
                )
                .await
            }
            FileAction::Remove => {
                self.remove(store, &write.path, Some(&write.validated), cancel, journal)
                    .await
            }
            FileAction::Move(dest) => {
                // The destination holds none of the source's text, so only its own pre-move text
                // is recorded; the source's validated text is checked as it is removed.
                self.put(store, dest, &write.new_text, None, cancel, journal)
                    .await?;
                self.remove(store, &write.path, Some(&write.validated), cancel, journal)
                    .await
            }
        }
    }

    /// Puts back every file the failed call touched, newest change first, and returns the error
    /// the model sees: the cause, which names the file it failed on, and whether the files are back.
    async fn roll_back(&self, cause: anyhow::Error, journal: Vec<Undo>) -> anyhow::Error {
        let mut stuck = Vec::new();
        let mut recreated = Vec::new();
        for undo in journal.iter().rev() {
            match self.restore(undo).await {
                Ok(true) => recreated.push(undo.path.display().to_string()),
                Ok(false) => {}
                Err(error) => stuck.push(format!("{}: {error:#}", undo.path.display())),
            }
        }
        let head = format!("{cause:#}.");
        if !stuck.is_empty() {
            return anyhow!(
                "{head} Rolling back failed, so these files may be changed: {}. Where a file existed, its pre-edit text is in the snapshot store; `snapshot restore` writes it back.",
                stuck.join("; ")
            );
        }
        if !recreated.is_empty() {
            return anyhow!(
                "{head} Every file holds its pre-edit text again. {} had been removed and was recreated from that text, so its permissions or symlink are not restored.",
                recreated.join(", ")
            );
        }
        anyhow!("{head} No file was changed.")
    }

    /// Writes `undo.before` back when the file still holds what this call left there. A file that
    /// already holds its pre-edit bytes is left alone. A write that failed halfway is repaired,
    /// because those partial bytes are what this call left. A file another call changed since is
    /// not overwritten: that later change is the one the model was told succeeded.
    /// Returns whether it recreated a file that was gone.
    async fn restore(&self, undo: &Undo) -> Result<bool> {
        with_file_mutation_queue(&undo.path, async {
            let host = self.host.host();
            let live = existing_bytes(host, &undo.path).await?;
            if live == undo.before {
                return Ok(false);
            }
            if undo.landed.as_ref() != Some(&live) {
                bail!("the file changed after this edit touched it");
            }
            match &undo.before {
                Some(bytes) => host.write_file(&undo.path, bytes).await?,
                None => host.remove_file(&undo.path).await?,
            }
            Ok(live.is_none())
        })
        .await
    }

    /// Writes `new_text` to `target`, in the BOM and line endings of the file it replaces. When
    /// `validated` is given, the live text must still equal it: the payload was lowered against
    /// that text, so a file changed since then is refused rather than overwritten.
    async fn put(
        &self,
        store: &SnapshotStore,
        target: &Path,
        new_text: &str,
        validated: Option<&str>,
        cancel: &CancellationToken,
        journal: &mut Vec<Undo>,
    ) -> Result<()> {
        with_file_mutation_queue(target, async {
            throw_if_cancelled(cancel, &self.aborted)?;
            let bytes = existing_bytes(self.host.host(), target).await?;
            let before = match bytes.as_deref() {
                Some(raw) => match std::str::from_utf8(raw) {
                    Ok(text) => Some(text),
                    Err(_) => bail!("the file is not valid UTF-8, so this edit would replace those bytes with U+FFFD. The file was not changed. Convert it to UTF-8, then edit that file."),
                },
                None => None,
            };
            check_validated(before, validated)?;
            if let Some(before) = before {
                record_before(store, target, before).await?;
            }
            journal.push(Undo::new(target, bytes.clone()));
            let written = write_styled(self.host.host(), target, new_text, before).await;
            note_landed(self.host.host(), target, journal).await;
            // The bytes are on disk; a failed note only costs one more read before a later write.
            let _ = store.note_written(target, &written?).await;
            Ok(())
        })
        .await
        .with_context(|| format!("edit {}", target.display()))
    }

    async fn remove(
        &self,
        store: &SnapshotStore,
        target: &Path,
        validated: Option<&str>,
        cancel: &CancellationToken,
        journal: &mut Vec<Undo>,
    ) -> Result<()> {
        with_file_mutation_queue(target, async {
            throw_if_cancelled(cancel, &self.aborted)?;
            let bytes = existing_bytes(self.host.host(), target).await?;
            let before = bytes.as_deref().map(String::from_utf8_lossy);
            check_validated(before.as_deref(), validated)?;
            if let Some(before) = before.as_deref() {
                record_before(store, target, before).await?;
            }
            journal.push(Undo::new(target, bytes.clone()));
            let outcome = self.host.host().remove_file(target).await;
            note_landed(self.host.host(), target, journal).await;
            outcome
        })
        .await
        .with_context(|| format!("edit {}", target.display()))
    }
}

/// What it takes to undo one write or remove of an anchored call: the file's raw bytes as they
/// stood in the mutation queue just before the change, `None` when there was no file, and the
/// bytes this call left when it released the queue. It is pushed before the change is attempted,
/// and `landed` is filled after, so a write that fails halfway is restored and a later change by
/// another call is not.
struct Undo {
    path: PathBuf,
    before: Option<Vec<u8>>,
    /// `None` when the step did not record what it left. `Some` is the bytes on disk after the
    /// attempt, including `Some(None)` when the file was gone.
    landed: Option<Option<Vec<u8>>>,
}

impl Undo {
    fn new(path: &Path, before: Option<Vec<u8>>) -> Self {
        Self {
            path: path.to_path_buf(),
            before,
            landed: None,
        }
    }
}

/// Records the bytes `path` holds after this step's attempt, so rollback can tell its own write
/// from a change another call made once the queue was released. A read failure leaves `landed`
/// unset, and restore then refuses to overwrite a file that is not already back.
async fn note_landed(host: &dyn ToolHost, path: &Path, journal: &mut [Undo]) {
    let Ok(landed) = existing_bytes(host, path).await else {
        return;
    };
    if let Some(undo) = journal.last_mut() {
        undo.landed = Some(landed);
    }
}

fn required_path(path: Option<String>) -> Result<String> {
    path.ok_or_else(|| {
        anyhow!("Edit tool input is invalid: path is required with edits and patch.")
    })
}

fn result(text: String, details: Option<Value>) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details,
        is_error: false,
        terminate: false,
    }
}

/// The file's bytes, or `None` when it does not exist yet.
async fn existing_bytes(host: &dyn ToolHost, path: &Path) -> Result<Option<Vec<u8>>> {
    if host.stat(path).await?.is_none() {
        return Ok(None);
    }
    Ok(Some(host.read_file(path).await?))
}

/// Refuses the write when the live file no longer holds the text the payload was lowered against,
/// so an edit that ran first in the same message is not overwritten.
fn check_validated(live: Option<&str>, validated: Option<&str>) -> Result<()> {
    let Some(validated) = validated else {
        return Ok(());
    };
    let live = live.map(edit_anchor::normalize_live).unwrap_or_default();
    if live == validated {
        return Ok(());
    }
    bail!("the file changed after this payload was validated; re-read it and re-author the hunk")
}

/// Records a file's text before an anchored write changes or removes it. The store keeps the
/// file's raw text, so a restore writes back its BOM and line endings. The tag is computed from
/// the normalized text, which is the text anchored tags are computed from.
async fn record_before(store: &SnapshotStore, path: &Path, text: &str) -> Result<()> {
    store.record(path, text).await?;
    Ok(())
}

/// Writes `new_text` with the BOM of `style` and the line endings each untouched line had in
/// `style`; `new_text` unchanged when there is no file to match. Returns the text written.
async fn write_styled(
    host: &dyn ToolHost,
    target: &Path,
    new_text: &str,
    style: Option<&str>,
) -> Result<String> {
    let text = match style {
        Some(content) => {
            let (bom, content) = split_bom(content);
            let edited = normalize_to_lf(new_text);
            format!("{bom}{}", restore_untouched_line_endings(content, &edited))
        }
        None => new_text.to_owned(),
    };
    host.write_file(target, text.as_bytes()).await?;
    Ok(text)
}

impl AgentTool for EditTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn prepare_arguments(&self, args: JsonObject) -> JsonObject {
        prepare_edit_arguments(args)
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args, cancel))
    }
}
