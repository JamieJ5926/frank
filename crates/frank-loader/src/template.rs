//! The one template renderer. `SYSTEM_TEMPLATE.md`, every role's `brief.md` and every playbook
//! skeleton render through `render`. A template names a value as `{{name}}` and keeps or drops text
//! with `{{#if flag}}…{{/if}}`. Values are filled in one pass, so a value that holds `{{…}}` comes out
//! as written. A name or flag nothing supplies is an error, so a template never reaches a model with
//! its braces showing.
//!
//! Lines are shaped so optional parts leave no trace: an `{{#if}}` or `{{/if}}` alone on its line
//! takes the line with it, and a `{{name}}` alone on its line that renders nothing leaves no line,
//! takes a `# Heading` directly above it, and swallows the blank line after it when one sits above.
//! A `{{text:name}}` shared text is the exception: an empty one keeps its heading.

use std::fmt;

/// The value every template may name for the person Frank works for, from `prompt.user`.
pub const USER: &str = "user";

/// The flag that keeps the delegation text, from `prompt.delegation`.
pub const DELEGATION: &str = "delegation";

/// The flag that keeps the lean-pace text, set per lane from its priority level's `pace`.
pub const LEAN: &str = "lean";

/// The flag that keeps the text for a run with the factory on (`factory.enabled`).
pub const FACTORY: &str = "factory";

/// The flag that keeps the text for a run with the factory off.
pub const PLAIN: &str = "plain";

/// The flag that keeps the online-research blocks, from `research.online` or a brief's `Research:` line.
pub const RESEARCH_ONLINE: &str = "researchOnline";

/// The flag that keeps the bounded external prior-art bullet, from `research.priorArt` or a brief's `Prior art:` line.
pub const PRIOR_ART_ONLINE: &str = "priorArtOnline";

/// The values and flags every template gets besides its own slots, read from the `[prompt]`
/// settings table and the `[factory]` table.
#[derive(Clone, Copy, Debug)]
pub struct Globals<'a> {
    pub user: &'a str,
    pub delegation: bool,
    pub lean: bool,
    pub factory: bool,
    pub research_online: bool,
    pub prior_art_online: bool,
}

impl<'a> Globals<'a> {
    pub fn values(&self) -> [(&'static str, &'a str); 1] {
        [(USER, self.user)]
    }

    pub fn flags(&self) -> [(&'static str, bool); 6] {
        [
            (DELEGATION, self.delegation),
            (LEAN, self.lean),
            (FACTORY, self.factory),
            (PLAIN, !self.factory),
            (RESEARCH_ONLINE, self.research_online),
            (PRIOR_ART_ONLINE, self.prior_art_online),
        ]
    }

    pub fn for_brief(&self, brief: &str) -> Globals<'a> {
        Globals {
            research_online: research_online(self.research_online, brief),
            prior_art_online: prior_art_online(self.prior_art_online, brief),
            ..*self
        }
    }
}

/// The online-research setting with a brief's last `Research: on` or `Research: off` line, if any,
/// overriding it.
pub fn research_online(setting: bool, brief: &str) -> bool {
    last_switch(setting, brief, "Research:")
}

/// The prior-art setting with a brief's last `Prior art: on` or `Prior art: off` line, if any,
/// overriding it.
pub fn prior_art_online(setting: bool, brief: &str) -> bool {
    last_switch(setting, brief, "Prior art:")
}

fn last_switch(setting: bool, brief: &str, label: &str) -> bool {
    let mut on = setting;
    for line in brief.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(label) {
            let v = rest.trim();
            if v.eq_ignore_ascii_case("on") {
                on = true;
            } else if v.eq_ignore_ascii_case("off") {
                on = false;
            }
        }
    }
    on
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// A `{{` with no `}}` after it.
    Unclosed,
    UnknownVariable {
        name: String,
        known: String,
    },
    UnknownFlag {
        name: String,
        known: String,
    },
    /// An `{{#if flag}}` with no `{{/if}}`.
    UnclosedIf {
        flag: String,
    },
    /// An `{{/if}}` with no `{{#if}}` open.
    StrayEndIf,
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unclosed => f.write_str("an opened `{{` has no closing `}}`"),
            Self::UnknownVariable { name, known } => {
                write!(
                    f,
                    "`{{{{{name}}}}}` names no variable; the variables are {known}"
                )
            }
            Self::UnknownFlag { name, known } => {
                write!(
                    f,
                    "`{{{{#if {name}}}}}` names no flag; the flags are {known}"
                )
            }
            Self::UnclosedIf { flag } => write!(f, "`{{{{#if {flag}}}}}` has no `{{{{/if}}}}`"),
            Self::StrayEndIf => f.write_str("`{{/if}}` closes no `{{#if}}`"),
        }
    }
}

impl std::error::Error for TemplateError {}

/// Renders `source`: drops the text of each `{{#if}}` whose flag is off, then fills each
/// `{{name}}` from `values`.
pub fn render(
    source: &str,
    values: &[(&str, &str)],
    flags: &[(&str, bool)],
) -> Result<String, TemplateError> {
    let kept = conditionals(source, values, flags)?;
    substitute(&kept, values)
}

/// Renders a seat's role text for a run with the factory on or off: its `{{#if factory}}` and
/// `{{#if plain}}` blocks keep one or the other. A text with no `{{` holds no block, so it is
/// returned as it stands and its bytes do not change. Any other braces stay literal.
pub fn render_factory(source: &str, factory: bool) -> String {
    if !source.contains("{{#if ") {
        return source.to_owned();
    }
    frank_fmt::text::render_blocks(source, &[(FACTORY, factory), (PLAIN, !factory)])
}

/// Renders a playbook's `{{#if factory}}`, `{{#if plain}}` and `{{#if researchOnline}}` blocks.
pub fn render_playbook(source: &str, factory: bool, research_online: bool) -> String {
    if !source.contains("{{#if ") {
        return source.to_owned();
    }
    frank_fmt::text::render_blocks(
        source,
        &[
            (FACTORY, factory),
            (PLAIN, !factory),
            (RESEARCH_ONLINE, research_online),
        ],
    )
}

enum Tag<'a> {
    If(&'a str),
    EndIf,
    Variable(&'a str),
}

fn tag(inner: &str) -> Tag<'_> {
    let inner = inner.trim();
    if let Some(flag) = inner.strip_prefix("#if ") {
        Tag::If(flag.trim())
    } else if inner == "/if" {
        Tag::EndIf
    } else {
        Tag::Variable(inner)
    }
}

/// `source` without the text of any `{{#if}}` block whose flag is off and without the block tags.
/// Variables pass through untouched, but every name and flag is checked here, so a typo inside a
/// block that is off today is still an error.
fn conditionals(
    source: &str,
    values: &[(&str, &str)],
    flags: &[(&str, bool)],
) -> Result<String, TemplateError> {
    let mut out = String::with_capacity(source.len());
    // Each open block's flag and whether it is on.
    let mut open: Vec<(&str, bool)> = Vec::new();
    let mut at = 0;
    while let Some(found) = source[at..].find("{{") {
        let start = at + found;
        let Some(len) = source[start + 2..].find("}}") else {
            return Err(TemplateError::Unclosed);
        };
        let end = start + 2 + len + 2;
        let kept = open.iter().all(|(_, on)| *on);
        let flag = match tag(&source[start + 2..end - 2]) {
            Tag::Variable(name) => {
                lookup(values, name)?;
                if kept {
                    out.push_str(&source[at..end]);
                }
                at = end;
                continue;
            }
            Tag::If(flag) => Some(flag),
            Tag::EndIf => None,
        };
        let line_start = source[..start].rfind('\n').map_or(0, |i| i + 1).max(at);
        let line_end = source[end..]
            .find('\n')
            .map_or(source.len(), |i| end + i + 1);
        let alone =
            source[line_start..start].trim().is_empty() && source[end..line_end].trim().is_empty();
        let (text_end, next) = if alone {
            (line_start, line_end)
        } else {
            (start, end)
        };
        if kept {
            out.push_str(&source[at..text_end]);
        }
        match flag {
            Some(flag) => {
                let on = flags
                    .iter()
                    .find(|(name, _)| *name == flag)
                    .map(|(_, on)| *on)
                    .ok_or_else(|| TemplateError::UnknownFlag {
                        name: flag.to_owned(),
                        known: listed(flags.iter().map(|(name, _)| *name), "#if "),
                    })?;
                open.push((flag, on));
            }
            None => {
                open.pop().ok_or(TemplateError::StrayEndIf)?;
            }
        }
        at = next;
    }
    if let Some((flag, _)) = open.last() {
        return Err(TemplateError::UnclosedIf {
            flag: (*flag).to_owned(),
        });
    }
    out.push_str(&source[at..]);
    Ok(out)
}

fn lookup<'v>(values: &[(&str, &'v str)], name: &str) -> Result<&'v str, TemplateError> {
    values
        .iter()
        .find(|(variable, _)| *variable == name)
        .map(|(_, value)| *value)
        .ok_or_else(|| TemplateError::UnknownVariable {
            name: name.to_owned(),
            known: listed(values.iter().map(|(name, _)| *name), ""),
        })
}

fn listed<'n>(names: impl Iterator<Item = &'n str>, prefix: &str) -> String {
    let names: Vec<String> = names
        .map(|name| format!("`{{{{{prefix}{name}}}}}`"))
        .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

/// The name and value of `line` when it is exactly one `{{name}}`, else None.
fn standalone<'l, 'v>(
    line: &'l str,
    values: &[(&str, &'v str)],
) -> Result<Option<(&'l str, &'v str)>, TemplateError> {
    let Some(inner) = line
        .trim()
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
    else {
        return Ok(None);
    };
    if inner.contains("{{") || inner.contains("}}") {
        return Ok(None);
    }
    let name = inner.trim();
    lookup(values, name).map(|value| Some((name, value)))
}

fn fill_line(line: &str, values: &[(&str, &str)], out: &mut String) -> Result<(), TemplateError> {
    let mut rest = line;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 2..];
        let end = tail.find("}}").ok_or(TemplateError::Unclosed)?;
        out.push_str(lookup(values, tail[..end].trim())?);
        rest = &tail[end + 2..];
    }
    out.push_str(rest);
    Ok(())
}

/// Fills every `{{name}}` in `body`, line by line, shaping the lines an empty value leaves.
fn substitute(body: &str, values: &[(&str, &str)]) -> Result<String, TemplateError> {
    let mut lines: Vec<String> = Vec::with_capacity(body.lines().count());
    let mut swallow_blank = false;
    let mut heading_above = false;
    for line in body.lines() {
        match standalone(line, values)? {
            Some((name, "")) => {
                // Optional parts take their heading; a shared `text:` slot keeps its own.
                if heading_above && !name.starts_with("text:") {
                    lines.pop();
                }
                swallow_blank = lines.last().is_some_and(|line| line.is_empty());
                heading_above = false;
                continue;
            }
            Some((_, text)) => lines.push(text.to_owned()),
            None => {
                if swallow_blank && line.trim().is_empty() {
                    continue;
                }
                let mut filled = String::with_capacity(line.len());
                fill_line(line, values, &mut filled)?;
                lines.push(filled);
            }
        }
        heading_above = line.starts_with("# ");
        swallow_blank = false;
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let mut out = lines.join("\n");
    if body.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}
