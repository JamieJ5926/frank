//! Playbooks: the `.md` files an agent runs by name, with a frontmatter header that carries the
//! model, thinking level, width and gate keys that launch uses.
//!
//! The header parser is the shared [`crate::frontmatter`] one, lifted from pi's
//! `prompt-templates.ts` (746d995) and old Frank's skills `agent.rs` (b134a9536). A
//! playbook's rows beat the profile's and the role's, and a launch override beats the playbook, so
//! the file is the second level of [`crate::models`]' one precedence rule.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use frank_types::ThinkingLevel;
use serde_json::Value;

use crate::frontmatter;

/// One playbook file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playbook {
    /// The file stem, the name a nearer directory replaces by.
    pub name: String,
    pub path: PathBuf,
    /// The model this playbook's launches use: a catalog id, `provider/id`, or an `@alias`.
    pub model: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    /// The rendered width the playbook asks its launches for, as a number of columns.
    pub width: Option<u16>,
    /// Whether the unit's planner, reviewer and verifier seats are required, optional or off.
    /// Each is `off` when its key is omitted.
    pub gates: SeatGates,
    pub body: String,
}

/// Whether a unit's seat is required, optional or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Gate {
    Required,
    Optional,
    #[default]
    Off,
}

/// The three gate keys of a playbook header: `planner_gate`, `reviewer_gate` and `verifier_gate`,
/// each with the value `required`, `optional` or `off`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeatGates {
    pub planner: Gate,
    pub reviewer: Gate,
    pub verifier: Gate,
}

impl Gate {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "required" => Some(Self::Required),
            "optional" => Some(Self::Optional),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

const MODEL_KEY: &str = "model";
const THINKING_KEY: &str = "thinkingLevel";
const WIDTH_KEY: &str = "width";
const PLANNER_GATE_KEY: &str = "planner_gate";
const REVIEWER_GATE_KEY: &str = "reviewer_gate";
const VERIFIER_GATE_KEY: &str = "verifier_gate";
/// Header words older playbooks still carry and nothing reads: ignored silently, not reported.
const RETIRED_KEYS: [&str; 7] = [
    "reviewers", "plan", "seats", "slots", "lines", "checks", "adapt",
];

impl Playbook {
    /// Parse one file. A scalar of the wrong type or an unknown level (`model`, `thinkingLevel`,
    /// `width`, a gate key) fails the file naming the key; so does unreadable YAML.
    pub fn parse(name: &str, path: &Path, text: &str) -> Result<Self, String> {
        let parsed = frontmatter::parse(text).map_err(|e| e.to_string())?;
        if !parsed.fields.is_object() {
            let kind = if parsed.fields.is_array() {
                "a list"
            } else {
                "a scalar"
            };
            return Err(format!(
                "{name}: frontmatter is {kind}, not a map of keys, so every key would be ignored"
            ));
        }
        let fields = &parsed.fields;
        let model = scalar_field(name, fields, MODEL_KEY, "a string", |value| {
            value.as_str().map(str::to_owned)
        })?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
        let thinking_level = scalar_field(
            name,
            fields,
            THINKING_KEY,
            "a thinking level name",
            |value| value.as_str().and_then(ThinkingLevel::from_name),
        )?;
        let width = scalar_field(
            name,
            fields,
            WIDTH_KEY,
            "a column count from 1 to 65535",
            |value| {
                value
                    .as_u64()
                    .and_then(|value| u16::try_from(value).ok())
                    .filter(|value| *value > 0)
            },
        )?;
        let gate = |key: &str| {
            scalar_field(name, fields, key, "required, optional or off", |value| {
                value.as_str().and_then(Gate::from_name)
            })
        };
        Ok(Self {
            name: name.to_owned(),
            path: path.to_path_buf(),
            model,
            thinking_level,
            width,
            gates: SeatGates {
                planner: gate(PLANNER_GATE_KEY)?.unwrap_or_default(),
                reviewer: gate(REVIEWER_GATE_KEY)?.unwrap_or_default(),
                verifier: gate(VERIFIER_GATE_KEY)?.unwrap_or_default(),
            },
            body: parsed.body,
        })
    }

    /// Every frontmatter key this parser does not read, so a typo (`thinking_level`) is a
    /// diagnostic instead of a silently ignored row.
    pub(crate) fn unknown_keys(text: &str) -> Vec<String> {
        let Ok(parsed) = frontmatter::parse(text) else {
            return Vec::new();
        };
        let Some(fields) = parsed.fields.as_object() else {
            return Vec::new();
        };
        fields
            .keys()
            .filter(|key| {
                ![
                    MODEL_KEY,
                    THINKING_KEY,
                    WIDTH_KEY,
                    PLANNER_GATE_KEY,
                    REVIEWER_GATE_KEY,
                    VERIFIER_GATE_KEY,
                ]
                .contains(&key.as_str())
                    && !RETIRED_KEYS.contains(&key.as_str())
            })
            .cloned()
            .collect()
    }
}

/// The value of scalar key `key`, read by `read`. `None` when the key is absent; an error naming the
/// key and what it must be when `read` finds the value the wrong type or unknown.
fn scalar_field<T>(
    name: &str,
    fields: &Value,
    key: &str,
    expected: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Result<Option<T>, String> {
    let Some(value) = fields.get(key) else {
        return Ok(None);
    };
    read(value)
        .map(Some)
        .ok_or_else(|| format!("{name}: frontmatter key `{key}` is not {expected}"))
}

/// Every playbook in `dirs`, nearest first: a name in a nearer directory replaces the same name
/// from a farther one. A refused nearer file (unreadable or unparseable) hides the farther file of
/// the same name too, and its diagnostic names the file. A directory that does not exist
/// contributes nothing.
pub fn load(dirs: &[PathBuf], diagnostics: &mut Vec<String>) -> BTreeMap<String, Playbook> {
    let mut playbooks = BTreeMap::new();
    let mut reserved = BTreeSet::new();
    for dir in dirs {
        for (name, playbook) in read_dir(dir, &reserved, diagnostics) {
            let claimed = reserved.insert(name.clone());
            if let (true, Some(playbook)) = (claimed, playbook) {
                playbooks.insert(name, playbook);
            }
        }
    }
    playbooks
}

/// The playbook `name` from the nearest directory that has it. A file that fails to parse is a
/// diagnostic and loads nothing, and the next directory is not tried: a broken nearer file is a
/// mistake to report, not a shadow to step over.
pub fn find(dirs: &[PathBuf], name: &str, diagnostics: &mut Vec<String>) -> Option<Playbook> {
    for dir in dirs {
        let path = dir.join(format!("{name}.md"));
        if !path.is_file() {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                diagnostics.push(format!("{}: {e}", path.display()));
                return None;
            }
        };
        for key in Playbook::unknown_keys(&text) {
            diagnostics.push(format!(
                "{}: unknown frontmatter key `{key}`",
                path.display()
            ));
        }
        return match Playbook::parse(name, &path, &text) {
            Ok(playbook) => Some(playbook),
            Err(e) => {
                diagnostics.push(format!("{}: {e}", path.display()));
                None
            }
        };
    }
    None
}

/// One entry per named `.md` file in `dir`, in sorted order: `Some` when it parsed, `None` when it
/// was refused. A refused file's diagnostic is pushed here.
fn read_dir(
    dir: &Path,
    reserved: &BTreeSet<String>,
    diagnostics: &mut Vec<String>,
) -> Vec<(String, Option<Playbook>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    let mut playbooks = Vec::new();
    for path in files {
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if reserved.contains(name) {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                diagnostics.push(format!("{}: {e}", path.display()));
                playbooks.push((name.to_owned(), None));
                continue;
            }
        };
        for key in Playbook::unknown_keys(&text) {
            diagnostics.push(format!(
                "{}: unknown frontmatter key `{key}`",
                path.display()
            ));
        }
        match Playbook::parse(name, &path, &text) {
            Ok(playbook) => {
                playbooks.push((name.to_owned(), Some(playbook)));
            }
            Err(e) => {
                diagnostics.push(format!("{}: {e}", path.display()));
                playbooks.push((name.to_owned(), None));
            }
        }
    }
    playbooks
}
