//! The `claude` row the Extensions tab lists for Claude Code's home. The row exists when the home declares a skill,
//! a hook, a command or a non-empty CLAUDE.md, checked in `<root>` and `<root>/.claude` as the Claude Code loader
//! reads them. A settings file that fails to read or parse counts as declaring one: its load error is the row.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{SourceRow, skill_files};

/// The hook events a Claude Code settings file may name.
const HOOK_EVENTS: [&str; 6] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
];

/// The `claude` row under `root` (`~/.claude`): one row with no tools when the home declares anything, else none.
pub(crate) fn rows(root: &Path) -> Vec<SourceRow> {
    let nested = root.join(".claude");
    let declared = skills_declared(&[root.join("skills"), nested.join("skills")])
        || settings_declared(&[root.join("settings.json"), nested.join("settings.json")])
        || commands_readable(&[root.join("commands"), nested.join("commands")])
        || claude_md_has_text(&[root.join("CLAUDE.md"), nested.join("CLAUDE.md")]);
    if declared {
        vec![SourceRow {
            name: "claude".to_owned(),
            tools: 0,
        }]
    } else {
        Vec::new()
    }
}

/// Whether a skill folder that exists lists a skill, or cannot be listed.
fn skills_declared(folders: &[PathBuf]) -> bool {
    folders
        .iter()
        .filter(|folder| folder.is_dir())
        .any(|folder| match skill_files::scan(folder) {
            Ok(skills) => !skills.is_empty(),
            Err(_) => true,
        })
}

/// Whether a settings file that exists declares a hook, or cannot be read or parsed.
fn settings_declared(files: &[PathBuf]) -> bool {
    files
        .iter()
        .filter(|file| file.is_file())
        .any(|file| match fs::read_to_string(file) {
            Ok(text) => hook_count(&text).is_none_or(|count| count > 0),
            Err(_) => true,
        })
}

/// How many hook commands a settings document declares. `None` where the Claude Code settings read fails: invalid
/// JSON, a `hooks` value that is not an object, an event name Frank does not know, or a group or hook that is
/// malformed, is not of type `command`, or lacks a `command` string or a numeric `timeout`.
fn hook_count(text: &str) -> Option<usize> {
    let root: Value = serde_json::from_str(text).ok()?;
    let hooks = match root.get("hooks") {
        None | Some(Value::Null) => return Some(0),
        Some(hooks) => hooks,
    };
    let mut count = 0;
    for (event, groups) in hooks.as_object()? {
        if !HOOK_EVENTS.contains(&event.as_str()) {
            return None;
        }
        for group in groups.as_array()? {
            let group = group.as_object()?;
            match group.get("matcher") {
                None | Some(Value::Null | Value::String(_)) => {}
                Some(_) => return None,
            }
            for hook in group.get("hooks")?.as_array()? {
                let hook = hook.as_object()?;
                if hook.get("type")?.as_str()? != "command" {
                    return None;
                }
                hook.get("command")?.as_str()?;
                match hook.get("timeout") {
                    None | Some(Value::Null) => {}
                    Some(Value::Number(timeout)) => {
                        timeout.as_u64()?;
                    }
                    Some(_) => return None,
                }
                count += 1;
            }
        }
    }
    Some(count)
}

/// Whether a commands folder that exists holds a `.md` file that reads.
fn commands_readable(folders: &[PathBuf]) -> bool {
    folders
        .iter()
        .filter_map(|folder| fs::read_dir(folder).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .any(|path| {
            path.extension().and_then(|ext| ext.to_str()) == Some("md")
                && path.file_stem().and_then(|stem| stem.to_str()).is_some()
                && fs::read_to_string(&path).is_ok()
        })
}

/// Whether the first CLAUDE.md that reads holds text. A file that reads empty still ends the search, as the loader's does.
fn claude_md_has_text(files: &[PathBuf]) -> bool {
    files
        .iter()
        .find_map(|file| fs::read_to_string(file).ok())
        .is_some_and(|text| !text.is_empty())
}
