//! Session HTML export: the standalone viewer file `frank --export` writes. The template (see
//! `assets/export-html/NOTICE.md`) is copied verbatim from beside the binary; the session rides
//! inside as a base64 JSON blob the template renders client-side.
//!
//! Reference: the export_html module of the reference repositories (include_str assets,
//! `generate_html` with `replacen`, `export_from_file`); pi `core/export-html/index.ts@746d995`
//! (default file name, "File not found" error, `JSON.stringify` of the parsed entries at :160).
//!
//! Free-form objects keep the file's key order because the workspace enables `serde_json`'s
//! `preserve_order`: pi writes the parsed entries and JavaScript keeps their insertion order. A
//! typed object's keys come out in the struct's field order instead.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use frank_types::handover::{Piece, RoundRun, pieces};
use frank_types::{AssistantContent, Message, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::session::entries::BashExecutionEntry;
use crate::session::store::millis_from_iso8601;
use crate::session::{SessionEntry, SessionHeader, SessionManager};

/// The viewer's files, read from `assets/export-html` beside the binary. Nothing is compiled in,
/// so editing a template or a palette takes effect without a rebuild.
struct Template {
    html: String,
    css: String,
    js: String,
    marked_js: String,
    highlight_js: String,
    theme: ExportTheme,
}

/// The text of `assets/export-html/<rel>`. A file the install did not copy is the error naming it.
fn read_template_file(rel: &str) -> Result<String> {
    frank_fs::assets::shipped_text(&format!("export-html/{rel}")).map_err(anyhow::Error::msg)
}

/// Reads every file the viewer is built from, once per export.
fn template() -> Result<Template> {
    let theme: ExportTheme = serde_json::from_str(&read_template_file("theme-dark.json")?)
        .context("parsing export-html/theme-dark.json")?;
    Ok(Template {
        html: read_template_file("template.html")?,
        css: read_template_file("template.css")?,
        js: read_template_file("template.js")?,
        marked_js: read_template_file("vendor/marked.min.js")?,
        highlight_js: read_template_file("vendor/highlight.min.js")?,
        theme,
    })
}

/// The palette the template's CSS placeholders take, generated into `theme-dark.json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportTheme {
    theme_vars: String,
    body_bg: String,
    container_bg: String,
    info_bg: String,
}

/// One registered tool as the template shows it. `export_from_file` never sets tools.
#[derive(Debug, Serialize)]
pub struct ToolSummary<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub parameters: &'a Value,
}

/// The session data embedded in an exported file; field names are the template's wire contract.
/// Absent optional sections are omitted, which the template treats as "not present".
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionExportData<'a> {
    pub header: &'a SessionHeader,
    pub entries: Vec<Value>,
    /// The hand-over parts of each reply that answers a round, by entry id and then by the index of
    /// the text block in the reply's content. `entries` keeps each reply's text as stored.
    pub handovers: BTreeMap<String, BTreeMap<usize, Vec<Value>>>,
    pub leaf_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolSummary<'a>>>,
}

/// Fill the export template: the CSS block, the inline scripts, and the base64 session data.
fn generate_html(data: &SessionExportData<'_>, template: &Template) -> Result<String> {
    let session_json = serde_json::to_string(data)?;
    let session_data = base64::engine::general_purpose::STANDARD.encode(session_json);
    let theme = &template.theme;
    let css = template
        .css
        .replacen("{{THEME_VARS}}", &theme.theme_vars, 1)
        .replacen("{{BODY_BG}}", &theme.body_bg, 1)
        .replacen("{{CONTAINER_BG}}", &theme.container_bg, 1)
        .replacen("{{INFO_BG}}", &theme.info_bg, 1);
    Ok(template
        .html
        .replacen("{{CSS}}", &css, 1)
        .replacen("{{JS}}", &template.js, 1)
        .replacen("{{SESSION_DATA}}", &session_data, 1)
        .replacen("{{MARKED_JS}}", &template.marked_js, 1)
        .replacen("{{HIGHLIGHT_JS}}", &template.highlight_js, 1))
}

/// Fill the template with `data`, write the page to `path` and return that path.
fn write_html(data: &SessionExportData<'_>, path: PathBuf) -> Result<PathBuf> {
    let html = generate_html(data, &template()?)?;
    std::fs::write(&path, html).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// `name` with `{name}` replaced by the input file name minus a trailing `.jsonl`, as pi's
/// `basename(path, ".jsonl")` does.
fn default_output_name(input: &Path, name: &str) -> String {
    let file_name = input
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = file_name.strip_suffix(".jsonl").unwrap_or(&file_name);
    name.replace("{name}", stem)
}

/// The entries as the embedded viewer reads them. A `bash_execution` entry becomes pi's `message`
/// entry with a `bashExecution` message, the only shape the viewer draws. Every other entry
/// serialises as stored.
fn export_entries(entries: &[Cow<'_, SessionEntry>]) -> Result<Vec<Value>> {
    entries
        .iter()
        .map(|entry| match &**entry {
            SessionEntry::BashExecution(run) => Ok(bash_export_entry(run)),
            other => Ok(serde_json::to_value(other)?),
        })
        .collect()
}

fn bash_export_entry(entry: &BashExecutionEntry) -> Value {
    let run = &entry.run;
    let mut message = json!({
        "role": "bashExecution",
        "command": run.command,
        "output": run.output,
    });
    if let Some(code) = run.exit_code {
        message["exitCode"] = json!(code);
    }
    message["cancelled"] = json!(run.cancelled);
    message["truncated"] = json!(run.truncated);
    message["excludeFromContext"] = json!(run.exclude_from_context);
    message["timestamp"] = json!(millis_from_iso8601(&entry.timestamp));
    json!({
        "type": "message",
        "id": entry.id,
        "parentId": entry.parent_id,
        "timestamp": entry.timestamp,
        "message": message,
    })
}

/// The hand-over parts of each reply that answers a round, by entry id and then by content index. A
/// reply answers a round when the round is open where it sits. Each of its text blocks is read on its
/// own, as the terminal reads it, and has parts only when it holds a valid hand-over block; any other
/// block is drawn from its entry as before. A round's state starts from its parent's, so each branch
/// carries its own. `entries` is in file order, where a parent comes before its children.
fn handover_parts(
    entries: &[Cow<'_, SessionEntry>],
) -> BTreeMap<String, BTreeMap<usize, Vec<Value>>> {
    let mut runs: HashMap<&str, RoundRun> = HashMap::new();
    let mut parts = BTreeMap::new();
    for entry in entries {
        let mut run = entry
            .parent_id()
            .and_then(|parent| runs.get(parent).copied())
            .unwrap_or_default();
        if let SessionEntry::Message(stored) = &**entry {
            run.see(&stored.message);
            if let Message::Assistant(reply) = &stored.message
                && run.open()
            {
                let blocks: BTreeMap<usize, Vec<Value>> = reply
                    .content
                    .iter()
                    .enumerate()
                    .filter_map(|(index, block)| {
                        let AssistantContent::Text(text) = block else {
                            return None;
                        };
                        let block_pieces = pieces(&text.text, false);
                        block_pieces
                            .iter()
                            .any(|piece| matches!(piece, Piece::Block(_)))
                            .then(|| (index, block_pieces.iter().map(piece_json).collect()))
                    })
                    .collect();
                if !blocks.is_empty() {
                    parts.insert(entry.id().to_owned(), blocks);
                }
            }
        }
        runs.insert(entry.id(), run);
    }
    parts
}

/// One part of a text block as the viewer reads it: its `text` as markdown, or a `block` as its line
/// and its readable text.
fn piece_json(piece: &Piece<'_>) -> Value {
    match piece {
        Piece::Text(text) => json!({ "kind": "text", "text": text }),
        Piece::Block(handover) => {
            json!({ "kind": "block", "line": handover.line(), "full": handover.readable() })
        }
        // A finished reply holds no block that is still being written.
        Piece::Writing => Value::Null,
    }
}

/// Export the session file at `input` to a standalone HTML viewer. The file goes to `output`
/// verbatim when given, otherwise to `name` with `{name}` replaced by the input's file name
/// without a trailing `.jsonl`, relative to the working directory. Returns the path as written.
///
/// # Errors
///
/// Returns an error when the input file is missing, does not hold a session, or the output
/// cannot be written.
pub fn export_from_file(input: &Path, output: Option<&Path>, name: &str) -> Result<PathBuf> {
    if !input.exists() {
        bail!("File not found: {}", input.display());
    }
    let manager = SessionManager::open_read_only(input)?;
    let entries = manager.entries_without_rewound()?;
    let data = SessionExportData {
        header: manager.header(),
        entries: export_entries(&entries)?,
        handovers: handover_parts(&entries),
        leaf_id: manager.leaf_id(),
        system_prompt: None,
        tools: None,
    };
    let path = match output {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from(default_output_name(input, name)),
    };
    write_html(&data, path)
}

/// Export the session held by `manager` to a standalone HTML viewer, with the `system_prompt` and
/// the `tools` the chat was built with. The file goes to `output` verbatim when given, otherwise to
/// `name` with `{name}` replaced by the session file's name minus a trailing `.jsonl`, as
/// `export_from_file` does through `default_output_name`, or by the header id when the manager has
/// no file. A relative path, the default name included, is joined onto `cwd`, the chat's working
/// directory, not the daemon's. Returns the absolute path written.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn export_session(
    manager: &SessionManager,
    system_prompt: &str,
    tools: &[Tool],
    output: Option<&Path>,
    name: &str,
    cwd: &Path,
) -> Result<PathBuf> {
    let path = cwd.join(match output {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from(match manager.path() {
            Some(file) => default_output_name(file, name),
            None => name.replace("{name}", &manager.header().id),
        }),
    });
    std::fs::write(&path, html_for(manager, Some(system_prompt), tools)?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The standalone viewer page for `manager`, as text: the same page `export_session` writes, for a
/// caller that seals it (`/share`) instead of saving it. `system_prompt` and `tools` are the chat's
/// own when it has them; a page read from a file carries neither.
///
/// # Errors
///
/// Returns an error when an entry cannot be serialized.
pub fn html_for(
    manager: &SessionManager,
    system_prompt: Option<&str>,
    tools: &[Tool],
) -> Result<String> {
    let summaries: Vec<ToolSummary<'_>> = tools
        .iter()
        .map(|tool| ToolSummary {
            name: &tool.name,
            description: &tool.description,
            parameters: &tool.parameters,
        })
        .collect();
    let entries = manager.entries_without_rewound()?;
    let data = SessionExportData {
        header: manager.header(),
        entries: export_entries(&entries)?,
        handovers: handover_parts(&entries),
        leaf_id: manager.leaf_id(),
        system_prompt,
        tools: (!tools.is_empty()).then_some(summaries),
    };
    generate_html(&data, &template()?)
}
