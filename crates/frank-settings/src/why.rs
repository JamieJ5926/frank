//! Why a setting holds its value: the file and line that set it, the comment right above that row, and
//! the newest change-log row about it. [`comment`] is the line a write leaves above a row it is given a
//! reason for.

use std::path::Path;

use anyhow::{Context, Result};

use crate::Loaded;
use crate::changes::{ChangeRow, read_changes};
use crate::config_api::under_prefix;
use crate::settings_d::display_path;
use crate::writeback::{is_yaml, yaml_line};

/// Where the value in force of one key comes from. Nothing is guessed: a part that no file states is `None`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Why {
    /// The layer file whose value wins, as `frank config` prints it. `None` when no file does: the
    /// built-in default, a profile or the `--config` overlay.
    pub file: Option<String>,
    /// The line of `file` that sets the key, from 1: the key's own line, or a table's `[header]`.
    pub line: Option<usize>,
    /// The comment block right above that line, without its `#`.
    pub reason: Option<String>,
    /// The newest change-log row of the key, of a table that holds it or of a row below it, whatever
    /// file that write went to.
    pub change: Option<ChangeRow>,
}

/// The comment line that records `why` above a row: `# why (<UTC date>): <why>`, on one line.
pub fn comment(why: &str) -> String {
    let now = frank_types::now_iso8601();
    let date = now.split_once('T').map_or(now.as_str(), |(date, _)| date);
    let text: String = why.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    format!("# why ({date}): {}", text.trim())
}

/// Explains the value in force of the dotted `key`, from the files as they are now.
pub fn why(loaded: &Loaded, agent_dir: &Path, key: &str) -> Result<Why> {
    let change = read_changes(agent_dir, usize::MAX, None)?
        .into_iter()
        .find(|row| under_prefix(key, &row.key) || under_prefix(&row.key, key));
    let Some(path) = loaded.source(key) else {
        return Ok(Why { file: None, line: None, reason: None, change });
    };
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let keys: Vec<&str> = key.split('.').collect();
    let line = if is_yaml(path) {
        yaml_line(&text, &keys)
    } else {
        toml_line(path, &text, &keys)?
    };
    Ok(Why {
        file: Some(display_path(agent_dir, path)),
        line: line.map(|line| line + 1),
        reason: line.and_then(|line| comment_above(&text, line)),
        change,
    })
}

/// The index of the line that sets `keys` in the TOML `text`, or `None` when it does not set them.
fn toml_line(path: &Path, text: &str, keys: &[&str]) -> Result<Option<usize>> {
    let doc = toml_edit::ImDocument::parse(text).with_context(|| format!("parsing {}", path.display()))?;
    let mut table: Option<&dyn toml_edit::TableLike> = Some(doc.as_table());
    let mut at = None;
    for key in keys {
        let Some((name, item)) = table.and_then(|table| table.get_key_value(key)) else {
            return Ok(None);
        };
        at = item.as_table().and_then(toml_edit::Table::span).or_else(|| name.span());
        table = item.as_table_like();
    }
    Ok(at.map(|at| text[..at.start].matches('\n').count()))
}

/// The comment lines that touch line `at` from above, each without its `#`.
fn comment_above(text: &str, at: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().take(at).collect();
    let start = lines
        .iter()
        .rposition(|line| !line.trim_start().starts_with('#'))
        .map_or(0, |line| line + 1);
    let block: Vec<&str> = lines[start..]
        .iter()
        .map(|line| line.trim_start().trim_start_matches('#').trim())
        .collect();
    Some(block.join("\n")).filter(|reason| !reason.trim().is_empty())
}
