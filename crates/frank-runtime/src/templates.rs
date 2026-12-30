//! Prompt templates (`/name args` commands), ported from pi's `core/prompt-templates.ts` (746d995).
//!
//! Like skills, a bad template file is a warning, never an error: it is reported as a
//! [`Diagnostic`] and skipped.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use frank_loader::frontmatter;
use frank_loader::skills::{Diagnostic, SkillSource};
use regex::{Captures, Regex};
use serde_json::Value;

pub use frank_types::PromptTemplate;

/// Load templates from each source in order, then from the commands directory, which is walked
/// recursively. The first template with a given name wins; a later one with the same name is
/// dropped and reported as a collision. A file already loaded under another path (a symlink) is
/// dropped silently.
pub fn load(
    sources: &[SkillSource],
    commands: Option<&Path>,
    max_chars: usize,
) -> (Vec<PromptTemplate>, Vec<Diagnostic>) {
    let mut templates: Vec<PromptTemplate> = Vec::new();
    let mut real_paths: HashSet<PathBuf> = HashSet::new();
    let mut diagnostics = Vec::new();
    let mut collisions = Vec::new();

    let scanned = sources
        .iter()
        .map(|source| match source {
            SkillSource::Dir(dir) | SkillSource::Shipped(dir) => scan_dir(dir, max_chars, false),
            SkillSource::Path(path) => scan_path(path, max_chars),
        })
        .chain(commands.map(|dir| scan_dir(dir, max_chars, true)));
    for (found, found_diagnostics) in scanned {
        diagnostics.extend(found_diagnostics);
        for template in found {
            let real = fs::canonicalize(&template.file_path)
                .unwrap_or_else(|_| template.file_path.clone());
            if real_paths.contains(&real) {
                continue;
            }
            if templates.iter().any(|kept| kept.name == template.name) {
                collisions.push(Diagnostic {
                    path: template.file_path,
                    message: format!("name \"/{}\" collision", template.name),
                });
            } else {
                real_paths.insert(real);
                templates.push(template);
            }
        }
    }

    diagnostics.extend(collisions);
    (templates, diagnostics)
}

/// Flat scans only the directory's own `.md` files; recursive also walks its subdirectories.
fn scan_dir(
    dir: &Path,
    max_chars: usize,
    recursive: bool,
) -> (Vec<PromptTemplate>, Vec<Diagnostic>) {
    let mut templates = Vec::new();
    let mut diagnostics = Vec::new();
    for (path, stem) in md_files(dir, recursive, &mut HashSet::new()) {
        match load_file(&path, &stem, max_chars) {
            Ok(template) => templates.push(template),
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }
    (templates, diagnostics)
}

/// The `(path, name)` of each `.md` file under `dir`, in load order: the directory's own files
/// by name, then each subdirectory's files depth first, in name order. Dot entries are skipped at
/// every level. A missing or unreadable directory, or an unreadable subdirectory, yields nothing.
/// Symlinks are followed; a broken one is skipped. A directory whose canonical path was already
/// walked, such as a symlink back to an ancestor, is skipped so a loop cannot recurse forever.
fn md_files(dir: &Path, recursive: bool, visited: &mut HashSet<PathBuf>) -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    let Ok(canonical) = fs::canonicalize(dir) else {
        return files;
    };
    if !visited.insert(canonical) {
        return files;
    }
    let Ok(read) = fs::read_dir(dir) else {
        return files;
    };
    // Node's readdirSync returns entries sorted by name; sorting keeps pi's order.
    let mut entries: Vec<fs::DirEntry> = read.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);

    let mut subdirs = Vec::new();
    for entry in entries {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if recursive {
                subdirs.push(path);
            }
            continue;
        }
        let Some(stem) = name.strip_suffix(".md") else {
            continue;
        };
        if meta.is_file() {
            files.push((path, stem.to_owned()));
        }
    }
    for subdir in subdirs {
        files.extend(md_files(&subdir, true, visited));
    }
    files
}

/// An explicit setting path: a directory is scanned like a `Dir` source, and one `.md` file loads
/// as a single template named by its stem. A missing path, or a file that is not markdown, is
/// reported.
fn scan_path(path: &Path, max_chars: usize) -> (Vec<PromptTemplate>, Vec<Diagnostic>) {
    let Ok(meta) = fs::metadata(path) else {
        return (
            Vec::new(),
            vec![Diagnostic {
                path: path.to_path_buf(),
                message: "prompt template path does not exist".to_owned(),
            }],
        );
    };
    if meta.is_dir() {
        return scan_dir(path, max_chars, false);
    }
    let file_name = path.file_name().map(|name| name.to_string_lossy());
    let stem = file_name
        .as_deref()
        .and_then(|name| name.strip_suffix(".md"))
        .filter(|_| meta.is_file());
    let Some(stem) = stem else {
        return (
            Vec::new(),
            vec![Diagnostic {
                path: path.to_path_buf(),
                message: "prompt template path is not a markdown file".to_owned(),
            }],
        );
    };
    match load_file(path, stem, max_chars) {
        Ok(template) => (vec![template], Vec::new()),
        Err(diagnostic) => (Vec::new(), vec![diagnostic]),
    }
}

fn load_file(path: &Path, name: &str, max_chars: usize) -> Result<PromptTemplate, Diagnostic> {
    let warn = |message: String| Diagnostic {
        path: path.to_path_buf(),
        message,
    };
    let bytes = fs::read(path).map_err(|err| warn(err.to_string()))?;
    // Invalid UTF-8 decodes to U+FFFD, as pi's utf-8 read does.
    let raw = String::from_utf8_lossy(&bytes);
    let parsed = frontmatter::parse(&raw).map_err(|err| warn(err.to_string()))?;

    // `hint` is the key old Frank's command files used for the same line.
    let description = ["description", "hint"]
        .iter()
        .find_map(|key| {
            parsed
                .fields
                .get(*key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        })
        .map_or_else(
            || first_line_description(&parsed.body, max_chars),
            str::to_owned,
        );
    let argument_hint = parsed
        .fields
        .get("argument-hint")
        .and_then(Value::as_str)
        .filter(|hint| !hint.is_empty())
        .map(str::to_owned);

    Ok(PromptTemplate {
        name: name.to_owned(),
        description,
        argument_hint,
        content: parsed.body,
        file_path: path.to_path_buf(),
    })
}

/// Pi cuts the first non-blank body line to 60 UTF-16 units; this counts chars, which differs only outside the BMP.
fn first_line_description(body: &str, max_chars: usize) -> String {
    let Some(line) = body.split('\n').find(|line| !line.chars().all(is_js_space)) else {
        return String::new();
    };
    match line.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line.to_owned(),
    }
}

/// Bash-style words: whitespace separates, and a quoted run (either quote) keeps its spaces.
/// A quote delimits only where a word starts or after `=` (`--model="a b"`), and only when a
/// matching quote follows; in prose (`don't`, `user's`) it stays literal, as in pi's default mode.
/// An empty word is dropped, so `""` yields nothing.
pub fn parse_command_args(args: &str) -> Vec<String> {
    let mut parsed = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for (at, c) in args.char_indices() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => current.push(c),
            None if (c == '"' || c == '\'')
                && (current.is_empty() || current.ends_with('='))
                && args[at + c.len_utf8()..].contains(c) =>
            {
                quote = Some(c);
            }
            None if is_js_space(c) => {
                if !current.is_empty() {
                    parsed.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        parsed.push(current);
    }
    parsed
}

/// JS `\s`. Rust's `is_whitespace` also takes U+0085, which JS does not, and misses U+FEFF, which JS does.
fn is_js_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// `${N:-default}`, then `${@:N}` / `${@:N:L}`, then `$N`, `$@`, `$ARGUMENTS`; the order matters
/// because the alternatives are tried left to right at each position, as in pi.
const PLACEHOLDER_PATTERN: &str =
    r"\$\{([0-9]+|ARGUMENTS|@):-([^}]*)\}|\$\{@:([0-9]+)(?::([0-9]+))?\}|\$(ARGUMENTS|@|[0-9]+)";

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(PLACEHOLDER_PATTERN).expect("placeholder pattern is valid"));

/// Single pass over the template: inserted values are never scanned again, so an argument that
/// looks like a placeholder stays literal.
pub fn substitute_args(content: &str, args: &[String]) -> String {
    let all_args = args.join(" ");
    PLACEHOLDER
        .replace_all(content, |caps: &Captures| {
            substitute_one(caps, args, &all_args)
        })
        .into_owned()
}

fn substitute_one(caps: &Captures, args: &[String], all_args: &str) -> String {
    if let Some(target) = caps.get(1) {
        let value = match target.as_str() {
            "@" | "ARGUMENTS" => all_args,
            digits => positional(args, digits),
        };
        return if value.is_empty() {
            caps[2].to_owned()
        } else {
            value.to_owned()
        };
    }
    if let Some(start) = caps.get(3) {
        // Index 0 is treated as 1, as pi does.
        let start = number(start.as_str()).saturating_sub(1).min(args.len());
        let end = match caps.get(4) {
            Some(length) => start
                .saturating_add(number(length.as_str()))
                .min(args.len()),
            None => args.len(),
        };
        return args[start..end].join(" ");
    }
    match &caps[5] {
        "@" | "ARGUMENTS" => all_args.to_owned(),
        digits => positional(args, digits).to_owned(),
    }
}

/// A digit run too large for `usize` names no argument, so it saturates past any list.
fn number(digits: &str) -> usize {
    digits.parse().unwrap_or(usize::MAX)
}

/// One-based; `$0` and anything past the list are empty.
fn positional<'a>(args: &'a [String], digits: &str) -> &'a str {
    number(digits)
        .checked_sub(1)
        .and_then(|index| args.get(index))
        .map_or("", String::as_str)
}

const COMMAND_PATTERN: &str = r"^/(\S+)(?:\s+([\s\S]*))?$";

static COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(COMMAND_PATTERN).expect("command pattern is valid"));

/// `/name args` expands to the template body with the arguments substituted. Anything else, or a
/// name no template has, comes back unchanged.
pub fn expand<'a>(text: &'a str, templates: &[PromptTemplate]) -> Cow<'a, str> {
    let Some(caps) = COMMAND.captures(text) else {
        return Cow::Borrowed(text);
    };
    let Some(template) = templates.iter().find(|template| template.name == caps[1]) else {
        return Cow::Borrowed(text);
    };
    let args = parse_command_args(caps.get(2).map_or("", |args| args.as_str()));
    // Re-read so an edit lands without a reload; a file that fails to read or parse keeps the body
    // the run loaded.
    let body = fs::read(&template.file_path)
        .ok()
        .and_then(|bytes| frontmatter::parse(&String::from_utf8_lossy(&bytes)).ok())
        .map_or_else(
            || Cow::Borrowed(template.content.as_str()),
            |parsed| Cow::Owned(parsed.body),
        );
    Cow::Owned(substitute_args(&body, &args))
}

/// The name a `/name args` line is judged by, or `None` for a non-command, a path name with a `/`
/// in it, or a `playbook:` name, which the playbook expansion judges.
pub fn judged_command_name(text: &str) -> Option<&str> {
    let name = COMMAND.captures(text.trim_start())?.get(1)?.as_str();
    (!name.contains('/') && !name.starts_with("playbook:")).then_some(name)
}

/// The error line for a `/name args` message whose name no command holds, or `None` when the text
/// is not a command or names one. `known` is every name the caller dispatches: built-in commands,
/// extension commands, prompt templates and `skill:<name>` rows. The line lists up to five close
/// names, so a typo shows its fix and the model is never called.
pub fn unknown_command(text: &str, known: &[&str]) -> Option<String> {
    let name = judged_command_name(text)?;
    if known.contains(&name) {
        return None;
    }
    let lower = name.to_lowercase();
    let mut close: Vec<(usize, &str)> = known
        .iter()
        .filter_map(|candidate| {
            let bare = candidate.strip_prefix("skill:").unwrap_or(candidate);
            let held = bare.to_lowercase();
            let distance = if held.starts_with(&lower) || lower.starts_with(&held) {
                0
            } else if held.contains(&lower) || lower.contains(&held) {
                1
            } else {
                let distance = edit_distance(&lower, &held);
                if distance > 2 {
                    return None;
                }
                distance + 1
            };
            Some((distance, *candidate))
        })
        .collect();
    close.sort_by_key(|&(distance, candidate)| (distance, candidate));
    close.truncate(5);
    let mut line = format!("Unknown command /{name}.");
    if close.is_empty() {
        line.push_str(" /help lists the commands.");
    } else {
        let names: Vec<String> = close.iter().map(|(_, name)| format!("/{name}")).collect();
        line.push_str(&format!(" Did you mean {}?", names.join(", ")));
    }
    Some(line)
}

/// The Levenshtein distance between two strings, over characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if ca == cb {
                diagonal
            } else {
                1 + diagonal.min(above).min(row[j])
            };
            diagonal = above;
        }
    }
    row[b.len()]
}
