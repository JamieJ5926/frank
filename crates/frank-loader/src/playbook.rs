use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use sha2::{Digest, Sha256};

use crate::brief::shipped_text;
use crate::frontmatter;
use crate::skills::{Diagnostic, SkillSource};

const PLAYBOOK_COMMAND: &str = "/playbook:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybookFile {
    name: String,
    path: PathBuf,
    /// Other installed copies of this playbook name, from later sources the loader scanned.
    copies: Vec<PathBuf>,
}

impl PlaybookFile {

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Other installed copies of this playbook name the loader found in later sources.
    pub fn copies(&self) -> &[PathBuf] {
        &self.copies
    }

    fn read_playbook(&self, factory: bool, research_online: bool) -> anyhow::Result<Playbook> {
        parse(&fs::read(&self.path)?, factory, research_online)
    }

    /// Each step's number and text, as `/playbook:` sends them.
    pub fn steps(
        &self,
        factory: bool,
        research_online: bool,
    ) -> anyhow::Result<Vec<(usize, String)>> {
        let playbook = self
            .read_playbook(factory, research_online)
            .with_context(|| format!("playbook {}", self.path.display()))?;
        Ok(playbook
            .steps
            .into_iter()
            .map(|step| (step.id.get(), step.text))
            .collect())
    }
}

struct Playbook {
    sha256: String,
    /// The text before step 1, sent ahead of the steps.
    preamble: String,
    steps: Vec<Step>,
}

struct Step {
    id: NonZeroUsize,
    text: String,
    body: String,
}

/// A playbook body's title, its first heading, followed by its use: the line `list` holds for that title,
/// else the body's first line that opens in bold or with `Use `. The bold `Reply:` line says what to
/// answer, not when to use the playbook, so it never counts. With neither line it is the title alone.
pub fn title_and_use(body: &str, list: &str) -> Option<String> {
    let title = body
        .lines()
        .find(|line| line.starts_with('#'))?
        .trim_start_matches('#')
        .trim();
    let entry = format!("- **{title}.** ");
    let usage = list.lines().find_map(|line| line.strip_prefix(&entry)).or_else(|| {
        body.lines().find(|line| {
            line.starts_with("Use ") || (line.starts_with("**") && !line.starts_with("**Reply:"))
        })
    });
    Some(match usage {
        Some(line) => format!("{title}. {}", line.replace("**", "")),
        None => title.to_owned(),
    })
}

pub fn load(sources: &[SkillSource]) -> (Vec<PlaybookFile>, Vec<Diagnostic>) {
    let mut playbooks: Vec<PlaybookFile> = Vec::new();
    let mut real_paths: HashSet<PathBuf> = HashSet::new();
    let mut diagnostics = Vec::new();
    let mut collisions = Vec::new();

    for source in sources {
        let shipped = matches!(source, SkillSource::Shipped(_));
        let found = match source {
            SkillSource::Dir(dir) | SkillSource::Shipped(dir) => Ok(scan_dir(dir)),
            SkillSource::Path(path) => scan_path(path),
        };
        let found = found.unwrap_or_else(|diagnostic| {
            diagnostics.push(diagnostic);
            Vec::new()
        });
        for playbook in found {
            let real = fs::canonicalize(&playbook.path).unwrap_or_else(|_| playbook.path.clone());
            if real_paths.contains(&real) {
                continue;
            }
            if let Some(kept) = playbooks.iter_mut().find(|kept| kept.name == playbook.name) {
                if !shipped {
                    let message = format!("name \"{}\" collision", playbook.name);
                    collisions.push(Diagnostic {
                        path: playbook.path.clone(),
                        message,
                    });
                }
                kept.copies.push(playbook.path);
            } else {
                real_paths.insert(real);
                playbooks.push(playbook);
            }
        }
    }

    diagnostics.extend(collisions);
    (playbooks, diagnostics)
}

fn scan_dir(dir: &Path) -> Vec<PlaybookFile> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<fs::DirEntry> = read.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    entries
        .iter()
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let file = file_name.to_string_lossy();
            if file.starts_with('.') {
                return None;
            }
            let stem = file.strip_suffix(".md")?;
            let path = entry.path();
            if !fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                return None;
            }
            Some(PlaybookFile {
                name: stem.to_owned(),
                path,
                copies: Vec::new(),
            })
        })
        .collect()
}

fn scan_path(path: &Path) -> Result<Vec<PlaybookFile>, Diagnostic> {
    let Ok(meta) = fs::metadata(path) else {
        return Err(Diagnostic {
            path: path.to_path_buf(),
            message: "playbook path does not exist".to_owned(),
        });
    };
    if meta.is_dir() {
        return Ok(scan_dir(path));
    }
    let stem = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .and_then(|name| name.strip_suffix(".md").map(str::to_owned))
        .filter(|_| meta.is_file());
    let Some(name) = stem else {
        return Err(Diagnostic {
            path: path.to_path_buf(),
            message: "playbook path is not a markdown file".to_owned(),
        });
    };
    Ok(vec![PlaybookFile {
        name,
        path: path.to_path_buf(),
        copies: Vec::new(),
    }])
}

pub(crate) fn expand<'a>(
    text: &'a str,
    playbooks: &[PlaybookFile],
    agent_dir: &Path,
    seed: &Path,
    factory: bool,
    research_online: bool,
) -> anyhow::Result<Cow<'a, str>> {
    let Some(command) = text.strip_prefix(PLAYBOOK_COMMAND) else {
        return Ok(Cow::Borrowed(text));
    };
    // A held steer joined by newline puts a newline after the name, as the chat's `\s+` rule does.
    let (name, rest) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let Some(file) = playbooks.iter().find(|candidate| candidate.name() == name) else {
        let known = if playbooks.is_empty() {
            "none".to_owned()
        } else {
            playbooks
                .iter()
                .map(PlaybookFile::name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        bail!("unknown playbook '{name}'; known playbooks: {known}");
    };
    let research_online = crate::template::research_online(research_online, rest);
    let playbook = file
        .read_playbook(factory, research_online)
        .with_context(|| format!("playbook {}", file.path.display()))?;
    let rest = frontmatter::js_trim(rest);
    let block = render(
        file.name(),
        &file.path.display().to_string(),
        &playbook,
        agent_dir,
        seed,
    )?;
    Ok(Cow::Owned(if rest.is_empty() {
        block
    } else {
        format!("{block}\n\n{rest}")
    }))
}

fn parse(raw: &[u8], factory: bool, research_online: bool) -> anyhow::Result<Playbook> {
    let sha256: String = Sha256::digest(raw)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let text = String::from_utf8_lossy(raw);
    let rendered = crate::template::render_playbook(&text, factory, research_online);
    let parsed = frontmatter::parse(&rendered)?;
    let lines = Lines::new(split_lines(&parsed.body), parsed.body_line);
    let (preamble, steps) = if (0..lines.len()).any(|index| lines.item(index).is_some()) {
        steps_from_list(&lines)?
    } else {
        check_headings(&lines)?;
        steps_from_headings(&lines)
    };
    if steps.is_empty() {
        bail!("playbook has no steps");
    }
    Ok(Playbook {
        sha256,
        preamble,
        steps,
    })
}

/// A playbook's lines, with the ones inside fenced code blocks marked. A fenced line is never a
/// heading or a step, so a Markdown sample inside a playbook is sent as written.
struct Lines<'a> {
    rows: Vec<&'a str>,
    fenced: Vec<bool>,
    /// The line of the original file that `rows[0]` is on.
    first_line: usize,
}

impl<'a> Lines<'a> {
    fn new(rows: Vec<&'a str>, first_line: usize) -> Self {
        let mut fenced = Vec::with_capacity(rows.len());
        let mut open: Option<(u8, usize)> = None;
        for row in &rows {
            let fence = fence_of(row);
            match (open, fence) {
                (None, Some(found)) => {
                    open = Some(found);
                    fenced.push(true);
                }
                (Some((mark, len)), Some((found_mark, found_len)))
                    if found_mark == mark && found_len >= len && is_bare_fence(row) =>
                {
                    open = None;
                    fenced.push(true);
                }
                (Some(_), _) => fenced.push(true),
                (None, None) => fenced.push(false),
            }
        }
        Self {
            rows,
            fenced,
            first_line,
        }
    }

    fn len(&self) -> usize {
        self.rows.len()
    }

    fn line_no(&self, index: usize) -> usize {
        self.first_line + index
    }

    fn heading(&self, index: usize) -> Option<(usize, &'a str)> {
        heading_of(self.rows[index]).filter(|_| !self.fenced[index])
    }

    fn item(&self, index: usize) -> Option<&'a str> {
        list_item_of(self.rows[index]).filter(|_| !self.fenced[index])
    }
}

/// The fence character and run length when `row` opens or closes a fenced code block: three or
/// more backticks or tildes after any indentation.
fn fence_of(row: &str) -> Option<(u8, usize)> {
    let bytes = row.trim_start().as_bytes();
    let mark = *bytes.first().filter(|byte| matches!(byte, b'`' | b'~'))?;
    let len = bytes.iter().take_while(|byte| **byte == mark).count();
    (len >= 3).then_some((mark, len))
}

/// A closing fence carries nothing after its run of fence characters.
fn is_bare_fence(row: &str) -> bool {
    let trimmed = row.trim();
    trimmed.bytes().all(|byte| byte == trimmed.as_bytes()[0])
}

/// The step headings of a heading-shaped playbook share one level. The title, its first heading,
/// may use another.
fn check_headings(lines: &Lines) -> anyhow::Result<()> {
    let mut title_seen = false;
    let mut first: Option<usize> = None;
    for index in 0..lines.len() {
        let Some((marks, text)) = lines.heading(index) else {
            continue;
        };
        let line_no = lines.line_no(index);
        if text.is_empty() {
            bail!("blank heading at line {line_no}");
        }
        if !title_seen {
            title_seen = true;
            continue;
        }
        match first {
            None => first = Some(marks),
            Some(fixed) if fixed != marks => bail!(
                "mixed heading level at line {line_no}: {} after {}",
                "#".repeat(marks),
                "#".repeat(fixed)
            ),
            Some(_) => {}
        }
    }
    Ok(())
}

/// Each numbered item is a step, and the lines under it up to the next item are its body.
/// Headings at any level are body text here. The lines before the first item are the preamble.
fn steps_from_list(lines: &Lines) -> anyhow::Result<(String, Vec<Step>)> {
    let items: Vec<(usize, &str)> = (0..lines.len())
        .filter_map(|index| lines.item(index).map(|text| (index, text)))
        .collect();
    let preamble = items.first().map_or(String::new(), |&(first, _)| {
        trim_blanks(&lines.rows[..first])
    });
    let mut steps = Vec::with_capacity(items.len());
    for (nth, &(start, text)) in items.iter().enumerate() {
        if text.trim().is_empty() {
            bail!("blank step at line {}", lines.line_no(start));
        }
        let end = items.get(nth + 1).map_or(lines.len(), |&(next, _)| next);
        steps.push(Step {
            id: NonZeroUsize::MIN.saturating_add(nth),
            text: text.to_owned(),
            body: trim_trailing_blanks(&lines.rows[start + 1..end]),
        });
    }
    Ok((preamble, steps))
}

/// The first heading is the title and each later heading is a step. The lines between the title
/// and the first step are the preamble.
fn steps_from_headings(lines: &Lines) -> (String, Vec<Step>) {
    let mut title_taken = false;
    let mut preamble: Vec<&str> = Vec::new();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    for index in 0..lines.len() {
        let line = lines.rows[index];
        if let Some((_, text)) = lines.heading(index) {
            if !title_taken {
                title_taken = true;
                continue;
            }
            sections.push((text, Vec::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        } else if title_taken {
            preamble.push(line);
        }
    }
    let steps = sections
        .into_iter()
        .enumerate()
        .map(|(nth, (text, body))| Step {
            id: NonZeroUsize::MIN.saturating_add(nth),
            text: text.to_owned(),
            body: trim_trailing_blanks(&body),
        })
        .collect();
    (trim_blanks(&preamble), steps)
}

fn render(
    name: &str,
    location: &str,
    playbook: &Playbook,
    agent_dir: &Path,
    seed: &Path,
) -> anyhow::Result<String> {
    let invocation = shipped_text(agent_dir, seed, "playbook_invocation.md")?;
    let steps = playbook
        .steps
        .iter()
        .map(render_step)
        .collect::<Vec<_>>()
        .join("\n\n");
    let body = if playbook.preamble.is_empty() {
        steps
    } else {
        format!("{}\n\n{steps}", playbook.preamble)
    };
    Ok(frank_fmt::text::fill(
        &invocation,
        &[
            ("name", name),
            ("location", location),
            ("sha256", &playbook.sha256),
            ("body", &body),
        ],
    ))
}

fn render_step(step: &Step) -> String {
    let mut block = format!("{}. {}", step.id, step.text);
    if !step.body.is_empty() {
        for row in step.body.split('\n') {
            block.push_str("\n   ");
            block.push_str(row);
        }
    }
    block
}

fn split_lines(bytes: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while let Some(at) = rest.find('\n') {
        let (row, tail) = rest.split_at(at);
        let row = row.strip_suffix('\r').unwrap_or(row);
        out.push(row);
        rest = &tail[1..];
    }
    if !rest.is_empty() {
        out.push(rest.strip_suffix('\r').unwrap_or(rest));
    }
    out
}

fn heading_of(line: &str) -> Option<(usize, &str)> {
    let bytes = line.as_bytes();
    let mut marks = 0;
    while marks < bytes.len() && bytes[marks] == b'#' {
        marks += 1;
    }
    if marks == 0 || marks >= bytes.len() || bytes[marks] != b' ' {
        return None;
    }
    let text = line[marks + 1..].trim();
    Some((marks, text))
}

fn list_item_of(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut digits = 0;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits == 0
        || digits + 1 >= bytes.len()
        || bytes[digits] != b'.'
        || bytes[digits + 1] != b' '
    {
        return None;
    }
    Some(&line[digits + 2..])
}

/// `rows` joined, without the blank rows at either end.
fn trim_blanks(rows: &[&str]) -> String {
    let start = rows
        .iter()
        .position(|row| !row.trim().is_empty())
        .unwrap_or(rows.len());
    trim_trailing_blanks(&rows[start..])
}

fn trim_trailing_blanks(rows: &[&str]) -> String {
    let end = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    rows[..end].join("\n")
}

