//! Claude plugin folders, read as Frank resource roots and hook commands.
//!
//! A Claude plugin is a directory holding `.claude-plugin/plugin.json` beside its pieces:
//! `skills/<name>/SKILL.md`, `commands/<name>.md`, `agents/<name>.md` and `hooks/hooks.json`. The
//! pieces are the same shapes Frank already reads, so a plugin needs no process and no wire: its
//! `skills/`, `commands/` and `agents/` directories become resource roots, and each command hook
//! in `hooks/hooks.json` becomes one hook command. The manifest's top-level `mcpServers` object is
//! kept for the MCP loader, which connects its servers beside `mcp.json`.
//!
//! Format reference: the Claude plugin pages on developers.claude.com (the plugins page),
//! section "Plugin structure" for the folder layout and "Hooks" for the `hooks.json` shape. The
//! donor's matcher is a regular expression over the tool name; Frank's matcher is an exact name or
//! a trailing `*`, so an alternation of plain names (`Bash|Edit`) is read as those names and any
//! other expression is reported and dropped.

use std::fs;
use std::path::{Path, PathBuf};

use frank_types::hook::HookEvent;
use serde_json::{Map, Value};

/// The file that marks a directory as a plugin.
pub const MANIFEST_FILE: &str = ".claude-plugin/plugin.json";
/// The pieces a plugin supplies, beside its manifest.
pub const SKILLS_DIR: &str = "skills";
pub const COMMANDS_DIR: &str = "commands";
pub const AGENTS_DIR: &str = "agents";
pub const HOOKS_FILE: &str = "hooks/hooks.json";

/// One command hook a plugin declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginHook {
    /// The name the disabled list uses: `claude:<plugin>:<event>:<index>`.
    pub name: String,
    pub event: HookEvent,
    /// A Frank matcher pattern: an exact tool name, a trailing `*`, or `*`.
    pub matcher: String,
    pub command: String,
}

/// One plugin: its name, its folder, the resource directories it has, and its command hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub name: String,
    pub root: PathBuf,
    pub skills: Option<PathBuf>,
    pub commands: Option<PathBuf>,
    pub agents: Option<PathBuf>,
    pub hooks: Vec<PluginHook>,
    /// The manifest's top-level `mcpServers` object, with `${CLAUDE_PLUGIN_ROOT}` replaced in
    /// every string. `None` when the manifest has no such object or it is not an object.
    pub mcp_servers: Option<Map<String, Value>>,
}

impl Plugin {
    /// The one-line summary `frank ext list` and the panel draw.
    pub fn provides(&self) -> String {
        let mut parts = Vec::new();
        for (count, singular, plural) in [
            (count_skills(self.skills.as_deref()), "skill", "skills"),
            (count_files(self.commands.as_deref()), "command", "commands"),
            (count_files(self.agents.as_deref()), "agent", "agents"),
            (self.hooks.len(), "hook", "hooks"),
        ] {
            match count {
                0 => {}
                1 => parts.push(format!("1 {singular}")),
                count => parts.push(format!("{count} {plural}")),
            }
        }
        parts.join(", ")
    }
}

/// Every plugin under `dirs`, in directory order, each directory holding either one plugin or
/// several. A directory that does not exist, or holds no plugin, is a diagnostic rather than an
/// error, so one bad entry never stops the run. A name a earlier plugin already took is kept by
/// the earlier one and reported.
pub fn discover(dirs: &[PathBuf]) -> (Vec<Plugin>, Vec<String>) {
    let mut plugins: Vec<Plugin> = Vec::new();
    let mut diagnostics = Vec::new();
    for dir in dirs {
        let mut found = Vec::new();
        if is_plugin(dir) {
            found.push(dir.clone());
        } else {
            match fs::read_dir(dir) {
                Ok(entries) => {
                    let mut children: Vec<PathBuf> = entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.path())
                        .filter(|path| !is_hidden(path) && is_plugin(path))
                        .collect();
                    children.sort();
                    found.extend(children);
                }
                Err(error) => {
                    diagnostics.push(format!("claude plugin root {}: {error}", dir.display()));
                    continue;
                }
            }
        }
        if found.is_empty() {
            diagnostics.push(format!(
                "claude plugin root {}: no {MANIFEST_FILE} in it or its children",
                dir.display()
            ));
        }
        for root in found {
            let (plugin, mut problems) = read_plugin(&root);
            diagnostics.append(&mut problems);
            if plugin.name.is_empty() {
                // `read_plugin` has already reported this plugin; a nameless plugin is not loaded.
                continue;
            }
            if let Some(holder) = plugins.iter().find(|kept| kept.name == plugin.name) {
                diagnostics.push(format!(
                    "claude plugin {}: name \"{}\" is already taken by {}",
                    plugin.root.display(),
                    plugin.name,
                    holder
                        .root
                        .parent()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default()
                ));
                continue;
            }
            plugins.push(plugin);
        }
    }
    (plugins, diagnostics)
}

/// Reads one plugin folder. The name comes from `plugin.json` and falls back to the folder name.
pub fn read_plugin(root: &Path) -> (Plugin, Vec<String>) {
    let mut diagnostics = Vec::new();
    let manifest = read_manifest(root);
    let name = manifest
        .as_ref()
        .ok()
        .and_then(|document| manifest_name_of(document, root).ok())
        .unwrap_or_else(|| {
            root.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned()
        });
    if name.is_empty() {
        diagnostics.push(format!(
            "claude plugin {}: plugin.json has no name and the folder has none either",
            root.display()
        ));
    }
    let dir = |piece: &str| {
        let path = root.join(piece);
        path.is_dir().then_some(path)
    };
    let hooks = match read_hooks(root, &name) {
        Ok((hooks, mut problems)) => {
            diagnostics.append(&mut problems);
            hooks
        }
        Err(problem) => {
            diagnostics.push(problem);
            Vec::new()
        }
    };
    let mcp_servers = match manifest {
        Ok(document) => plugin_mcp_servers(document, root, &mut diagnostics),
        Err(_) => None,
    };
    (
        Plugin {
            name,
            skills: dir(SKILLS_DIR),
            commands: dir(COMMANDS_DIR),
            agents: dir(AGENTS_DIR),
            hooks,
            mcp_servers,
            root: root.to_path_buf(),
        },
        diagnostics,
    )
}

/// The plugin `name` from `<root>/.claude-plugin/plugin.json`, or the one line that says why the
/// manifest cannot be used: the file is missing, does not parse, or has no name.
pub fn manifest_name_result(root: &Path) -> Result<String, String> {
    manifest_name_of(&read_manifest(root)?, root)
}

/// The parsed `<root>/.claude-plugin/plugin.json`, or the one line that says why it cannot be read.
fn read_manifest(root: &Path) -> Result<Value, String> {
    let path = root.join(MANIFEST_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return Err(format!("no plugin manifest: {}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("cannot parse plugin manifest {}: {error}", path.display()))
}

/// The `name` a parsed manifest holds, trimmed. An empty name is the one line that says so.
fn manifest_name_of(document: &Value, root: &Path) -> Result<String, String> {
    let name = document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if name.is_empty() {
        return Err(format!(
            "plugin manifest {} has no name",
            root.join(MANIFEST_FILE).display()
        ));
    }
    Ok(name.to_owned())
}

/// The manifest's top-level `mcpServers` object, with `${CLAUDE_PLUGIN_ROOT}` replaced by the
/// plugin folder in every string. Absent is `None` silently; any other shape is `None` and one
/// diagnostic.
fn plugin_mcp_servers(
    mut document: Value,
    root: &Path,
    diagnostics: &mut Vec<String>,
) -> Option<Map<String, Value>> {
    match std::mem::take(document.get_mut("mcpServers")?) {
        Value::Object(mut servers) => {
            let folder = root.display().to_string();
            for server in servers.values_mut() {
                replace_plugin_root(server, &folder);
            }
            Some(servers)
        }
        other => {
            diagnostics.push(format!(
                "claude plugin {}: mcpServers as {} is not read yet",
                root.display(),
                json_shape(&other)
            ));
            None
        }
    }
}

/// Replaces `${CLAUDE_PLUGIN_ROOT}` with `folder` in every string under `value`. Object keys are
/// left as written.
fn replace_plugin_root(value: &mut Value, folder: &str) {
    match value {
        Value::String(text) => *text = text.replace("${CLAUDE_PLUGIN_ROOT}", folder),
        Value::Array(items) => {
            for item in items {
                replace_plugin_root(item, folder);
            }
        }
        Value::Object(fields) => {
            for field in fields.values_mut() {
                replace_plugin_root(field, folder);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The English name of a JSON value's shape, for a diagnostic.
fn json_shape(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Whether `dir` holds a plugin manifest.
pub fn is_plugin(dir: &Path) -> bool {
    dir.join(MANIFEST_FILE).is_file()
}

/// The command hooks in `<root>/hooks/hooks.json`. An unsupported event or matcher is a
/// diagnostic and that hook is dropped; the rest of the file still loads.
fn read_hooks(root: &Path, plugin: &str) -> Result<(Vec<PluginHook>, Vec<String>), String> {
    let path = root.join(HOOKS_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let document: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut diagnostics = Vec::new();
    let mut hooks = Vec::new();
    let Some(events) = document.get("hooks").and_then(Value::as_object) else {
        diagnostics.push(format!("{}: no \"hooks\" object", path.display()));
        return Ok((hooks, diagnostics));
    };
    for (event, entries) in events {
        let Some(event) = supported_event(event) else {
            diagnostics.push(format!(
                "{}: {event} hooks are not read yet; session hooks are their own unit",
                path.display()
            ));
            continue;
        };
        let Some(entries) = entries.as_array() else {
            diagnostics.push(format!("{}: {event:?} is not a list", path.display()));
            continue;
        };
        for entry in entries {
            let matcher = entry.get("matcher").and_then(Value::as_str).unwrap_or("");
            // Only a tool event reads its matcher; the others run once under `*`, so an alternation
            // does not run the same command once per alternative.
            let matchers = match event {
                HookEvent::PreToolUse | HookEvent::PostToolUse => frank_matchers(matcher),
                _ => Some(vec![String::from("*")]),
            };
            let Some(matchers) = matchers else {
                diagnostics.push(format!(
                    "{}: matcher {matcher:?} is a regular expression Frank does not read; the hook is dropped",
                    path.display()
                ));
                continue;
            };
            let Some(commands) = entry.get("hooks").and_then(Value::as_array) else {
                diagnostics.push(format!(
                    "{}: a {event:?} entry has no \"hooks\" list",
                    path.display()
                ));
                continue;
            };
            for command in commands {
                if command.get("type").and_then(Value::as_str) != Some("command") {
                    continue;
                }
                let Some(text) = command.get("command").and_then(Value::as_str) else {
                    continue;
                };
                for matcher in &matchers {
                    hooks.push(PluginHook {
                        name: format!("claude:{plugin}:{}:{}", event.wire(), hooks.len()),
                        event,
                        matcher: matcher.clone(),
                        command: text.to_owned(),
                    });
                }
            }
        }
    }
    Ok((hooks, diagnostics))
}

/// The hook events a Claude plugin's command hooks reach.
fn supported_event(name: &str) -> Option<HookEvent> {
    match name {
        "PreToolUse" => Some(HookEvent::PreToolUse),
        "PostToolUse" => Some(HookEvent::PostToolUse),
        "SessionStart" => Some(HookEvent::SessionStart),
        "UserPromptSubmit" => Some(HookEvent::UserPromptSubmit),
        "Stop" => Some(HookEvent::Stop),
        _ => None,
    }
}

/// The Frank matcher patterns a Claude matcher asks for. Empty and `*` match every tool; an
/// alternation of plain names (`Bash|Edit`) becomes those names, lowercased, because Claude names
/// a tool where Frank names it in lower case. Anything else is `None`.
pub fn frank_matchers(matcher: &str) -> Option<Vec<String>> {
    let matcher = matcher.trim();
    if matcher.is_empty() || matcher == "*" {
        return Some(vec![String::from("*")]);
    }
    let mut patterns = Vec::new();
    for alternative in matcher.split('|') {
        let name = alternative.trim();
        let plain = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        if !plain {
            return None;
        }
        patterns.push(name.to_ascii_lowercase());
    }
    Some(patterns)
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

fn count_skills(dir: Option<&Path>) -> usize {
    let Some(dir) = dir else { return 0 };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join("SKILL.md").is_file())
        .count()
}

fn count_files(dir: Option<&Path>) -> usize {
    let Some(dir) = dir else { return 0 };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md")
        })
        .count()
}
