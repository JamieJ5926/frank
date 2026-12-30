//! Rule files (`rules/*.md` and a root `RULES.md`) under the roots the caller passes in, one rules
//! directory a caller names outright (`load_dir`), the per-role filter over them, the advisory list
//! shown to the model, and the `rule://<name>` resolver. Donor: the earlier loader's `rules.rs` and
//! `rule_resolver.rs` (b134a9536). The donor's root guessing is gone: the caller owns the roots.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frontmatter;

/// One rule file: YAML frontmatter plus a markdown body. Source: the earlier loader's rules.rs (b134a9536),
/// reshaped to Frank's rule roots and to `frontmatter::parse`, and narrowed per role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFile {
    pub name: String,
    pub description: String,
    pub always_apply: bool,
    /// Reaches a lane seat (frontmatter `lanes`, default true). `false` keeps the rule off every lane.
    pub lanes: bool,
    /// Fires only while the turn has made no tool call (frontmatter noToolCallBefore: true).
    pub no_tool_call_before: bool,
    pub condition: Vec<String>,
    /// The reaches the rule's `condition` matches fire in: `text` (the default) or `opening`.
    pub scope: Vec<String>,
    /// Fires on a run of tool calls instead of matched text (frontmatter `toolRun`).
    pub tool_run: Option<RuleToolRun>,
    pub body: String,
    pub source: PathBuf,
}

/// A run of tool calls a rule fires on, from its `toolRun` frontmatter: `limit` calls to one of
/// `tools` with no call to `without` among them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleToolRun {
    /// The tool names whose calls count.
    pub tools: Vec<String>,
    /// The tool whose call resets the count; `None` resets on no tool.
    pub without: Option<String>,
    /// The count that fires the rule; never 0.
    pub limit: usize,
}

/// Rule files under `roots`, most specific root first. A root contributes `rules/*.md` (sorted) then
/// its `RULES.md`. The first rule with a given name wins; a repeat and an unreadable file are pushed
/// to `diagnostics` as one warning line each. The result is sorted by name.
pub fn load(roots: &[PathBuf], diagnostics: &mut Vec<String>) -> Vec<RuleFile> {
    let mut out: Vec<RuleFile> = Vec::new();
    for root in roots {
        for rule in load_files(root_rule_files(root, diagnostics), diagnostics) {
            if out.iter().any(|existing| existing.name == rule.name) {
                diagnostics.push(format!(
                    "warning: rule {} in {} repeats a name already loaded; skipped",
                    rule.name,
                    rule.source.display()
                ));
                continue;
            }
            out.push(rule);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The rule files directly in one rules directory, in file-name order: `*.md` only, with no
/// `RULES.md` from a parent, no repeat-name de-dupe and no name sort. `addr.rulesDir` names the
/// directory itself, and a name repeated there resolves to the first file.
pub fn load_dir(dir: &Path, diagnostics: &mut Vec<String>) -> Vec<RuleFile> {
    load_files(md_files(dir, diagnostics), diagnostics)
}

/// Each path read and parsed into a rule, in the order given. An unreadable file is a diagnostic and
/// is skipped, as is a file whose frontmatter a rule cannot honour.
fn load_files(paths: Vec<PathBuf>, diagnostics: &mut Vec<String>) -> Vec<RuleFile> {
    let mut rules = Vec::with_capacity(paths.len());
    for path in paths {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                diagnostics.push(format!("warning: cannot read rule {}: {e}", path.display()));
                continue;
            }
        };
        if let Some(rule) = parse_rule(&text, path, diagnostics) {
            rules.push(rule);
        }
    }
    rules
}

/// The rules a role receives: `None` keeps none, `Some(names)` keeps the named ones in the order
/// listed, and a name no rule answers to is a warning. `Some(&[])` keeps none either.
pub fn for_role(
    rules: Vec<RuleFile>,
    names: Option<&[String]>,
    diagnostics: &mut Vec<String>,
) -> Vec<RuleFile> {
    let Some(names) = names else {
        return Vec::new();
    };
    let mut pool = rules;
    let mut kept = Vec::with_capacity(names.len());
    for name in names {
        match pool.iter().position(|rule| &rule.name == name) {
            Some(index) => kept.push(pool.swap_remove(index)),
            None => diagnostics.push(format!("warning: rules: no rule named {name}")),
        }
    }
    kept
}

/// Slugs whose always-apply rule is inlined in full in the index (see [`advisory_index`]): a rule
/// whose name contains one of these rides in every prompt verbatim; every other always-apply rule
/// is one index line. The five are the principles a run must never have to go and read first.
pub const ALWAYS_INLINE_SLUGS: &[&str] = &[
    "evidence-before-claims",
    "fix-root-causes",
    "prove-it-works",
    "foundational-thinking",
    "subtract-before-you-add",
];

/// Rules as an index: a heading line when `heading` is set, then one line per rule — its name and
/// its description cut to at most 120 characters. The full body is not in the prompt; it arrives on
/// trigger/interrupt (a `condition` or `toolRun` fire) or on a `rule://<name>` read. A rule with
/// neither trigger is marked `[on-read]`, because its body never arrives by itself. The exception is
/// a rule named in [`ALWAYS_INLINE_SLUGS`], whose body is inlined in full verbatim under its index
/// line; that line is the name alone, with no description. Empty when `rules` is empty.
pub fn advisory_index(rules: &[RuleFile], heading: bool) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if heading {
        out.push_str(
            "Always-apply index; bodies: trigger or `rule://<name>`. Stubs below are inlined in full.",
        );
    }
    for rule in rules {
        let inlined = ALWAYS_INLINE_SLUGS
            .iter()
            .any(|slug| rule.name.contains(slug));
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("- ");
        out.push_str(&rule.name);
        let body = rule.body.trim();
        if inlined && !body.is_empty() {
            out.push_str("\n\n");
            out.push_str(body);
            continue;
        }
        let desc = preview_description(&rule.description, 120);
        if !desc.is_empty() {
            out.push_str(": ");
            out.push_str(&desc);
        }
        if !inlined && rule.tool_run.is_none() && rule.condition.is_empty() {
            out.push_str(" [on-read]");
        }
    }
    out
}

/// The fewest characters a sentence cut keeps; a shorter one drops the routing hint.
const MIN_SENTENCE_CHARS: usize = 40;

/// One line of text cut to at most `max_chars` characters: whitespace collapsed. A cut description
/// ends after its last complete sentence (a `.` before a space and an uppercase letter, closing a
/// word with no other `.`, so not `e.g.`) when that keeps at least [`MIN_SENTENCE_CHARS`], else at
/// a word end in an ellipsis.
fn preview_description(text: &str, max_chars: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || one_line.chars().count() <= max_chars {
        return one_line;
    }
    let boundary: String = one_line.chars().take(max_chars - 1).collect();
    let sentence = boundary
        .rmatch_indices('.')
        .find(|&(at, _)| {
            let mut rest = one_line[at + 1..].chars();
            rest.next() == Some(' ')
                && rest.next().is_some_and(char::is_uppercase)
                && !boundary[..at]
                    .rsplit(' ')
                    .next()
                    .is_some_and(|word| word.contains('.'))
        })
        .map(|(at, _)| &boundary[..=at])
        .filter(|sentence| sentence.chars().count() >= MIN_SENTENCE_CHARS);
    if let Some(sentence) = sentence {
        return sentence.to_owned();
    }
    let word = boundary
        .rfind(' ')
        .map(|at| boundary[..at].trim_end())
        .filter(|word| !word.is_empty())
        .unwrap_or(&boundary);
    format!("{word}…")
}

/// The rule `uri` names, searched in `role` first and then in `dir`. The name is the host segment up
/// to the first `/`, `?` or `#`, percent-decoded; a miss is
/// `Unknown rule: <name>\nAvailable: <names|none>` over both sets, role names first. Source: donor
/// rule_resolver.rs.
pub fn rule_for<'a>(
    role: &'a [RuleFile],
    dir: &'a [RuleFile],
    uri: &str,
) -> Result<&'a RuleFile, String> {
    let Some(rest) = uri.strip_prefix("rule://") else {
        return Err(format!("invalid rule URI: {uri}"));
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let name = percent_decode(&rest[..end]);
    if name.is_empty() {
        return Err("rule:// URL requires a rule name: rule://<name>".to_string());
    }
    role.iter()
        .chain(dir)
        .find(|rule| rule.name == name)
        .ok_or_else(|| unknown_rule_error(role, dir, &name))
}

/// The rule file `uri` names, as written (frontmatter included), else its body.
pub fn resolve_uri(role: &[RuleFile], dir: &[RuleFile], uri: &str) -> Result<String, String> {
    let rule = rule_for(role, dir, uri)?;
    Ok(fs::read_to_string(&rule.source)
        .ok()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| rule.body.clone()))
}

/// The directory under a rules root whose `.md` files are rules; `RULES.md` at the root is one too.
pub const RULES_DIR: &str = "rules";

/// The rule file at a rules root, beside `RULES_DIR`.
pub const RULES_FILE: &str = "RULES.md";

fn root_rule_files(root: &Path, diagnostics: &mut Vec<String>) -> Vec<PathBuf> {
    let mut paths = md_files(&root.join(RULES_DIR), diagnostics);
    let root_md = root.join(RULES_FILE);
    if root_md.is_file() {
        paths.push(root_md);
    }
    paths
}

/// The `*.md` files directly in `dir`, sorted by path. A missing directory has none.
fn md_files(dir: &Path, diagnostics: &mut Vec<String>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    match fs::read_dir(dir) {
        Ok(entries) => {
            paths.extend(
                entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().is_some_and(|x| x == "md")),
            );
            paths.sort();
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => diagnostics.push(format!(
            "warning: cannot read rules dir {}: {e}",
            dir.display()
        )),
    }
    paths
}

/// An unparseable frontmatter block is reported and the rule still loads under its file stem, with the
/// whole file as its body. A `scope` or `toolRun` value the matcher cannot honour is an error that
/// names the file, and the rule does not load: a rule whose key is silently ignored is one that never
/// fires where its author meant it to.
fn parse_rule(text: &str, source: PathBuf, diagnostics: &mut Vec<String>) -> Option<RuleFile> {
    let fallback = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rule")
        .to_string();
    let front = match frontmatter::parse(text) {
        Ok(front) => front,
        Err(e) => {
            diagnostics.push(format!(
                "warning: rule {} has unparseable frontmatter, loaded as plain text: {e}",
                source.display()
            ));
            return Some(RuleFile {
                name: fallback,
                description: String::new(),
                always_apply: source.file_name().is_some_and(|name| name == "RULES.md"),
                lanes: true,
                no_tool_call_before: false,
                condition: Vec::new(),
                scope: Vec::new(),
                tool_run: None,
                body: text.to_string(),
                source,
            });
        }
    };
    let fields = &front.fields;
    let scope = match scope_field(fields) {
        Ok(scope) => scope,
        Err(error) => return refuse(source, error, diagnostics),
    };
    let tool_run = match tool_run_field(fields) {
        Ok(tool_run) => tool_run,
        Err(error) => return refuse(source, error, diagnostics),
    };
    if tool_run.is_some() && bool_field(fields, "noToolCallBefore") {
        return refuse(
            source,
            "toolRun and noToolCallBefore cannot both be set".to_string(),
            diagnostics,
        );
    }
    let lanes = match fields.get("lanes") {
        None => true,
        Some(Value::Bool(lanes)) => *lanes,
        Some(_) => {
            diagnostics.push(format!(
                "warning: rule {} has a non-boolean lanes value; lanes stays true",
                source.display()
            ));
            true
        }
    };
    Some(RuleFile {
        name: str_field(fields, "name")
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback),
        description: str_field(fields, "description").unwrap_or_default(),
        always_apply: bool_field(fields, "alwaysApply")
            || source.file_name().is_some_and(|name| name == "RULES.md"),
        lanes,
        no_tool_call_before: bool_field(fields, "noToolCallBefore"),
        condition: string_list(fields.get("condition")),
        scope,
        tool_run,
        body: front.body,
        source,
    })
}

/// Reports the frontmatter error with the file it is in, and loads no rule.
fn refuse(source: PathBuf, error: String, diagnostics: &mut Vec<String>) -> Option<RuleFile> {
    diagnostics.push(format!("error: rule {}: {error}", source.display()));
    None
}

/// The rule's `scope` values: `text` (the default reach) or `opening`, and nothing else. The matcher
/// has no reach for any other value, so it is an error rather than a rule that never fires.
fn scope_field(fields: &Value) -> Result<Vec<String>, String> {
    let scope = string_list(fields.get("scope"));
    for value in &scope {
        if value != "text" && value != "opening" {
            return Err(format!(
                "unknown scope \"{value}\": scope is text or opening"
            ));
        }
    }
    Ok(scope)
}

/// The rule's `toolRun` table: the tools whose calls count, the tool whose call resets the count, and
/// the count that fires the rule. `None` when the key is absent; a table that names no tool or a
/// limit below 1 is an error, since such a rule could never fire.
fn tool_run_field(fields: &Value) -> Result<Option<RuleToolRun>, String> {
    let Some(table) = fields.get("toolRun") else {
        return Ok(None);
    };
    let tools = string_list(table.get("tools"));
    if tools.is_empty() {
        return Err("toolRun needs a tools list".to_string());
    }
    let without = match table.get("without") {
        None | Some(Value::Null) => None,
        Some(Value::String(tool)) if !tool.is_empty() => Some(tool.clone()),
        Some(_) => return Err("toolRun without must name one tool".to_string()),
    };
    let limit = table.get("limit").and_then(Value::as_u64).unwrap_or(0);
    let Ok(limit) = usize::try_from(limit) else {
        return Err(format!("toolRun limit {limit} is too large"));
    };
    if limit == 0 {
        return Err("toolRun needs a limit of 1 or more".to_string());
    }
    Ok(Some(RuleToolRun {
        tools,
        without,
        limit,
    }))
}

fn str_field(fields: &Value, key: &str) -> Option<String> {
    fields.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn bool_field(fields: &Value, key: &str) -> bool {
    fields.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    if let Some(items) = value.and_then(Value::as_array) {
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        value
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default()
    }
}

fn unknown_rule_error(role: &[RuleFile], dir: &[RuleFile], name: &str) -> String {
    let names: Vec<&str> = role
        .iter()
        .chain(dir)
        .map(|rule| rule.name.as_str())
        .collect();
    let available = if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    };
    format!("Unknown rule: {name}\nAvailable: {available}")
}

/// Decodes `%XX` pairs (either hex case) and leaves every other byte as written. `+` is not a space.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hi) = bytes.get(i + 1).copied().and_then(hex_value)
            && let Some(lo) = bytes.get(i + 2).copied().and_then(hex_value)
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
