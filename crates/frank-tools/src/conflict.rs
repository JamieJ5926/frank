//! `conflict://` merge-conflict blocks: the per-session registry `read` fills, the renderer
//! behind `read conflict://<N>`, and the splicer behind `write conflict://<N>`.
//!
//! A block is registered when `read <path>:conflicts` surfaces it, and it keeps its id until that
//! block is resolved or the recorded markers stop matching the file. `write` replaces only the
//! marker region recorded for the id, so the lines around it stay where they are.
//!
//! Source: a reference harness's conflict-detect.ts at a pinned commit
//! (`scanConflictLines`, `ConflictHistory`, `spliceConflict`, `expandContentTokens`,
//! `parseConflictUri`) and tools/conflict-uri.ts (`resolveConflict`, `resolveAllConflicts`,
//! `parseBulkDirectives`), MIT. Cut: the hashline and snapshot machinery, which Frank has no
//! equivalent of, and the delimiter-balance half of the boundary-echo repair.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, bail};

pub const OURS_MARKER: &str = "<<<<<<<";
pub const BASE_MARKER: &str = "|||||||";
pub const SEPARATOR: &str = "=======";
pub const THEIRS_MARKER: &str = ">>>>>>>";

/// One unresolved block as it sits in a file. Line numbers are 0-based indexes into the file's
/// lines; `end` is the `>>>>>>>` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: u32,
    pub path: PathBuf,
    /// The path as the model wrote it, which is what a receipt names.
    pub display: String,
    pub start: usize,
    pub separator: usize,
    pub end: usize,
    pub base: Option<usize>,
    pub ours_label: Option<String>,
    pub base_label: Option<String>,
    pub theirs_label: Option<String>,
    pub ours: Vec<String>,
    pub base_lines: Option<Vec<String>>,
    pub theirs: Vec<String>,
}

impl Block {
    /// The whole recorded marker region, `<<<<<<<` line through `>>>>>>>` line.
    fn region(&self) -> Vec<String> {
        let mut out = vec![marker_line(OURS_MARKER, self.ours_label.as_deref())];
        out.extend(self.ours.iter().cloned());
        if let Some(base) = &self.base_lines {
            out.push(marker_line(BASE_MARKER, self.base_label.as_deref()));
            out.extend(base.iter().cloned());
        }
        out.push(SEPARATOR.to_owned());
        out.extend(self.theirs.iter().cloned());
        out.push(marker_line(THEIRS_MARKER, self.theirs_label.as_deref()));
        out
    }
}

fn marker_line(marker: &str, label: Option<&str>) -> String {
    match label {
        Some(label) => format!("{marker} {label}"),
        None => marker.to_owned(),
    }
}

/// A block found by scanning, before it has an id or a place in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scanned {
    pub start: usize,
    pub separator: usize,
    pub end: usize,
    pub base: Option<usize>,
    pub ours_label: Option<String>,
    pub base_label: Option<String>,
    pub theirs_label: Option<String>,
    pub ours: Vec<String>,
    pub base_lines: Option<Vec<String>>,
    pub theirs: Vec<String>,
}

impl Scanned {
    fn into_block(self, id: u32, path: PathBuf, display: String) -> Block {
        Block {
            id,
            path,
            display,
            start: self.start,
            separator: self.separator,
            end: self.end,
            base: self.base,
            ours_label: self.ours_label,
            base_label: self.base_label,
            theirs_label: self.theirs_label,
            ours: self.ours,
            base_lines: self.base_lines,
            theirs: self.theirs,
        }
    }
}

/// Every complete marker block in `source`, in file order. An unterminated block is not a block:
/// a half-written marker set would otherwise be offered for resolution.
pub fn scan(source: &str) -> Vec<Scanned> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Idle,
        Ours,
        Base,
        Theirs,
    }

    let lines: Vec<&str> = source.split('\n').map(strip_cr).collect();
    let mut blocks = Vec::new();
    let mut phase = Phase::Idle;
    let mut partial: Option<Scanned> = None;

    for (index, line) in lines.iter().enumerate() {
        if let Some(label) = match_marker(line, OURS_MARKER) {
            partial = Some(Scanned {
                start: index,
                separator: index,
                end: index,
                base: None,
                ours_label: label,
                base_label: None,
                theirs_label: None,
                ours: Vec::new(),
                base_lines: None,
                theirs: Vec::new(),
            });
            phase = Phase::Ours;
            continue;
        }
        if phase == Phase::Idle {
            continue;
        }
        if let Some(label) = match_marker(line, BASE_MARKER) {
            match partial.as_mut() {
                Some(block) if phase == Phase::Ours => {
                    block.base = Some(index);
                    block.base_label = label;
                    block.base_lines = Some(Vec::new());
                    phase = Phase::Base;
                }
                _ => {
                    partial = None;
                    phase = Phase::Idle;
                }
            }
            continue;
        }
        if *line == SEPARATOR {
            match partial.as_mut() {
                Some(block) if matches!(phase, Phase::Ours | Phase::Base) => {
                    block.separator = index;
                    phase = Phase::Theirs;
                }
                _ => {
                    partial = None;
                    phase = Phase::Idle;
                }
            }
            continue;
        }
        if let Some(label) = match_marker(line, THEIRS_MARKER) {
            if phase == Phase::Theirs
                && let Some(mut done) = partial.take()
            {
                done.end = index;
                done.theirs_label = label;
                blocks.push(done);
            } else {
                partial = None;
            }
            phase = Phase::Idle;
            continue;
        }
        let Some(block) = partial.as_mut() else {
            continue;
        };
        match phase {
            Phase::Ours => block.ours.push((*line).to_owned()),
            Phase::Base => {
                if let Some(base) = block.base_lines.as_mut() {
                    base.push((*line).to_owned());
                }
            }
            Phase::Theirs => block.theirs.push((*line).to_owned()),
            Phase::Idle => {}
        }
    }
    blocks
}

/// The marker's label, when `line` starts with `marker` and the rest is a label (`<<<<<<< HEAD`)
/// or empty. A line with more angle brackets than the marker is not a marker for it.
fn match_marker(line: &str, marker: &str) -> Option<Option<String>> {
    let rest = line.strip_prefix(marker)?;
    if rest.starts_with(marker.chars().next()?) {
        return None;
    }
    let rest = rest.trim();
    Some((!rest.is_empty()).then(|| rest.to_owned()))
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Whether `source` still holds the exact recorded region for `block`.
pub fn present(source: &str, block: &Block) -> bool {
    locate(&source.split('\n').map(strip_cr).collect::<Vec<_>>(), block).is_some()
}

/// The id-addressable blocks one session has surfaced, oldest id first.
#[derive(Debug, Default)]
pub struct Conflicts {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    next_id: u32,
    blocks: BTreeMap<u32, Block>,
}

impl Conflicts {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record the blocks `source` holds for `path`, returning their ids in file order. A block
    /// already registered at the same start line keeps its id, so a re-read after resolving one
    /// block never renumbers the rest, and its recorded region is refreshed to what is on disk now.
    pub fn register(&self, path: &Path, display: &str, source: &str) -> Vec<u32> {
        let scanned = scan(source);
        let mut state = self.lock();
        let mut ids = Vec::with_capacity(scanned.len());
        for block in scanned {
            let existing = state
                .blocks
                .values()
                .find(|known| known.path == path && known.start == block.start)
                .map(|known| known.id);
            let id = match existing {
                Some(id) => id,
                None => {
                    state.next_id += 1;
                    state.next_id
                }
            };
            state.blocks.insert(
                id,
                block.into_block(id, path.to_path_buf(), display.to_owned()),
            );
            ids.push(id);
        }
        ids
    }

    pub fn get(&self, id: u32) -> Option<Block> {
        self.lock().blocks.get(&id).cloned()
    }

    pub fn all(&self) -> Vec<Block> {
        self.lock().blocks.values().cloned().collect()
    }

    pub fn remove(&self, id: u32) {
        self.lock().blocks.remove(&id);
    }

    /// Drop every block for `path` whose recorded region is no longer in `source`.
    pub fn prune(&self, path: &Path, source: &str) {
        let mut state = self.lock();
        state
            .blocks
            .retain(|_, block| block.path != path || present(source, block));
    }
}

/// Which side of a block to render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Ours,
    Theirs,
    Base,
}

impl Scope {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "ours" => Some(Self::Ours),
            "theirs" => Some(Self::Theirs),
            "base" => Some(Self::Base),
            _ => None,
        }
    }
}

/// A parsed `conflict://<N>`, `conflict://<N>/<scope>` or `conflict://*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// `None` is the `*` wildcard, which only a write accepts.
    pub id: Option<u32>,
    pub scope: Option<Scope>,
}

pub fn parse_target(path: &str) -> Result<Option<Target>> {
    let Some(rest) = path.strip_prefix("conflict://") else {
        return Ok(None);
    };
    let (id_part, scope_part) = match rest.split_once('/') {
        Some((id, scope)) => (id, Some(scope)),
        None => (rest, None),
    };
    if id_part == "*" {
        if let Some(scope) = scope_part {
            bail!("conflict://* takes no scope: drop '/{scope}' or name a numeric id");
        }
        return Ok(Some(Target {
            id: None,
            scope: None,
        }));
    }
    let id = id_part
        .parse::<u32>()
        .ok()
        .filter(|id| *id >= 1)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid conflict URI {path:?}: use `conflict://<N>`, `conflict://<N>/<scope>` or `conflict://*`, where N is an id `read` registered"
            )
        })?;
    let scope = match scope_part {
        None => None,
        Some(scope) => Some(Scope::parse(scope).ok_or_else(|| {
            anyhow::anyhow!("invalid conflict scope '/{scope}': use ours, theirs or base")
        })?),
    };
    Ok(Some(Target {
        id: Some(id),
        scope,
    }))
}

/// The lines of one side, or of the whole block, with the 1-based file line number the first one
/// carries.
pub fn render(block: &Block, scope: Option<Scope>) -> Result<(Vec<String>, usize)> {
    match scope {
        None => Ok((block.region(), block.start + 1)),
        Some(Scope::Ours) => Ok((block.ours.clone(), block.start + 2)),
        Some(Scope::Theirs) => Ok((block.theirs.clone(), block.separator + 2)),
        Some(Scope::Base) => {
            let Some(base) = &block.base_lines else {
                bail!(
                    "conflict #{} has no base section (a 2-way merge); `/base` needs a diff3 conflict",
                    block.id
                );
            };
            let line = block.base.map(|base| base + 2).unwrap_or(block.start + 2);
            Ok((base.clone(), line))
        }
    }
}

/// Expand the `@ours` / `@theirs` / `@base` / `@both` shorthand. A token only expands when it is
/// the whole line, so `@ours` inside real code passes through.
pub fn expand(content: &str, block: &Block) -> Result<String> {
    let mut out = Vec::new();
    for line in content.split('\n') {
        match strip_cr(line) {
            "@ours" => out.extend(block.ours.iter().cloned()),
            "@theirs" => out.extend(block.theirs.iter().cloned()),
            "@base" => match &block.base_lines {
                Some(base) => out.extend(base.iter().cloned()),
                None => bail!(
                    "conflict #{} has no base section (a 2-way merge); `@base` needs a diff3 conflict",
                    block.id
                ),
            },
            "@both" => {
                out.extend(block.ours.iter().cloned());
                out.extend(block.theirs.iter().cloned());
            }
            _ => out.push(line.to_owned()),
        }
    }
    Ok(out.join("\n"))
}

/// Where the recorded region sits in the file now, plus whether the region used CRLF endings.
fn locate(lines: &[&str], block: &Block) -> Option<(usize, bool)> {
    let expected: Vec<String> = block.region();
    let matches_at = |start: usize| -> bool {
        start + expected.len() <= lines.len()
            && expected
                .iter()
                .zip(&lines[start..start + expected.len()])
                .all(|(want, got)| want == got)
    };
    if matches_at(block.start) {
        return Some((block.start, lines[block.start].ends_with('\r')));
    }
    let mut found = None;
    for start in 0..lines.len() {
        if matches_at(start) {
            if found.is_some() {
                // Two identical regions: the recorded one cannot be told apart, so refuse rather
                // than splice the wrong one.
                return None;
            }
            found = Some(start);
        }
    }
    found.map(|start| (start, lines[start].ends_with('\r')))
}

/// What a splice changed besides the block: the count of replacement lines dropped because they
/// repeated the code directly around the region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Splice {
    pub dropped: usize,
}

/// Replace `block`'s recorded marker region in `source` with `replacement`.
///
/// Models regularly paste the whole resolved function, so replacement lines that exactly repeat
/// two or more consecutive lines directly above or below the region are dropped: those lines are
/// still on disk and a verbatim splice would duplicate them.
pub fn splice(source: &str, block: &Block, replacement: &str) -> Result<(String, Splice)> {
    let lines: Vec<&str> = source.split('\n').collect();
    let stripped: Vec<&str> = lines.iter().map(|line| strip_cr(line)).collect();
    let (start, crlf) = locate(&stripped, block).ok_or_else(|| {
        anyhow::anyhow!(
            "conflict #{} is no longer in {}: the recorded marker block does not match the file. Re-read it with `{}:conflicts` to register it again",
            block.id,
            block.display,
            block.display
        )
    })?;
    let end = start + block.region().len();

    let replacement = replacement
        .strip_suffix("\r\n")
        .or_else(|| replacement.strip_suffix('\n'))
        .unwrap_or(replacement);
    let mut inserted: Vec<String> = replacement
        .split('\n')
        .map(|line| strip_cr(line).to_owned())
        .collect();
    let above: Vec<&str> = stripped[..start].to_vec();
    let below: Vec<&str> = stripped[end..].to_vec();
    let dropped = trim_echo(&mut inserted, &above, &below);
    if crlf {
        let last = inserted.len().saturating_sub(1);
        for (index, line) in inserted.iter_mut().enumerate() {
            if index < last || end < lines.len() {
                line.push('\r');
            }
        }
    }

    let mut next: Vec<String> = lines[..start]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
    next.extend(inserted);
    next.extend(lines[end..].iter().map(|line| (*line).to_owned()));
    Ok((next.join("\n"), Splice { dropped }))
}

/// Drop replacement lines that repeat the two or more lines directly above, then directly below,
/// the region. A pasted prefix is the context ending at the region, so it is an echo only when it
/// equals the tail of the lines above in file order. A single echoed line is left alone: one line
/// is not proof of an echo.
fn trim_echo(inserted: &mut Vec<String>, above: &[&str], below: &[&str]) -> usize {
    let mut dropped = 0;
    let limit = inserted.len().min(above.len());
    for width in (2..=limit).rev() {
        let prefix: Vec<&str> = inserted[..width]
            .iter()
            .map(|line| strip_cr(line))
            .collect();
        if prefix == above[above.len() - width..] {
            inserted.drain(..width);
            dropped += width;
            break;
        }
    }
    let limit = inserted.len().min(below.len());
    for width in (2..=limit).rev() {
        let tail: Vec<&str> = inserted[inserted.len() - width..]
            .iter()
            .map(|line| strip_cr(line))
            .collect();
        if tail == below[..width] {
            inserted.truncate(inserted.len() - width);
            dropped += width;
            break;
        }
    }
    dropped
}

/// One `<id>: @side` line of a `conflict://*` per-id block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directive {
    pub id: u32,
    pub token: String,
}

/// Parse a `conflict://*` body made only of `<id>: @side` lines.
///
/// `None` means no line is directive-shaped, so the whole content is a uniform replacement.
/// A body that mixes directives with anything else is an error: without that check a mixed body
/// would fall through to uniform mode and paste the directive text into every block.
pub fn parse_directives(content: &str) -> Result<Option<Vec<Directive>>> {
    let mut directives: Vec<Directive> = Vec::new();
    let mut stray: Option<String> = None;
    let mut saw = false;
    for raw in content.split('\n') {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        match directive_of(line) {
            Some((id, token)) => {
                saw = true;
                if directives.iter().any(|known| known.id == id) {
                    bail!("bulk directive lists conflict #{id} twice; each id may appear once");
                }
                directives.push(Directive { id, token });
            }
            None => {
                stray.get_or_insert_with(|| line.to_owned());
            }
        }
    }
    if !saw {
        return Ok(None);
    }
    if let Some(line) = stray {
        bail!(
            "malformed `conflict://*` block: every line must be `<id>: @side` with side one of @ours/@theirs/@base/@both (first bad line: `{}`). Resolve a block with literal content through its own `conflict://<id>` write",
            truncate(&line, 60)
        );
    }
    Ok(Some(directives))
}

fn directive_of(line: &str) -> Option<(u32, String)> {
    let line = line.strip_prefix('#').unwrap_or(line);
    let (head, tail) = line.split_once([':', '='])?;
    let id = head.trim().parse::<u32>().ok()?;
    let token = tail.trim();
    matches!(token, "@ours" | "@theirs" | "@base" | "@both").then(|| (id, token.to_owned()))
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    text.chars()
        .take(width.saturating_sub(1))
        .collect::<String>()
        + "…"
}
