//! Path resolution for tool arguments. Port of the upstream TypeScript `core/tools/path-utils.ts` and the
//! `normalizePath` and `resolvePath` helpers from `utils/paths.ts`, at commit 746d995.
//!
//! Cut: the Windows shell path forms, the async `resolveReadPathAsync` and `pathExists` (no async
//! read path in M1), and tilde expansion of the base directory (the runtime passes an absolute
//! cwd).

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use url::Url;

/// macOS puts this character before AM and PM in screenshot names.
const NARROW_NO_BREAK_SPACE: char = '\u{202F}';
/// macOS puts this character in screenshot names where users type an apostrophe.
const CURLY_APOSTROPHE: &str = "\u{2019}";

static SCREENSHOT_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i) (AM|PM)\.").expect("static pattern is valid"));

fn is_unicode_space(ch: char) -> bool {
    matches!(
        ch,
        '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// The upstream `expandPath`: unicode spaces become ASCII spaces, one leading `@` is stripped, `~` is
/// expanded to the home directory, and `file://` URLs become local paths.
pub fn expand_path(input: &str) -> Result<PathBuf> {
    let spaced: String = input
        .chars()
        .map(|ch| if is_unicode_space(ch) { ' ' } else { ch })
        .collect();
    let text = spaced.strip_prefix('@').unwrap_or(spaced.as_str());

    if tilde_suffix(text).is_some() {
        return expand_tilde(text);
    }
    if text.starts_with("file://") {
        return Url::parse(text)?
            .to_file_path()
            .map_err(|()| anyhow!("not a local file URL: {text}"));
    }
    Ok(PathBuf::from(text))
}

/// The real path of an existing local file: its symlinks resolved, so a symlinked spelling names the same file as
/// the path `git rev-parse --show-toplevel` gives a checkout. A path that does not exist is returned as written.
pub fn real_path(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_owned(),
        |real| real.to_string_lossy().into_owned(),
    )
}

/// The suffix of a bare `~` or home-relative path, but not a `~user` spelling.
fn tilde_suffix(text: &str) -> Option<&str> {
    text.strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A leading `~` or `~/` replaced with the home directory, and any other value unchanged. `Err`
/// only when a value names the home directory and no home directory is known.
/// Source: upstream TypeScript at commit 746d995, `packages/coding-agent/src/core/tools/path-utils.ts` `expandPath` (the
/// `~` rule) and old Frank `crates/frank_config/src/paths_config.rs` `expand` at earlier Frank release.
pub fn expand_tilde(value: &str) -> Result<PathBuf> {
    let Some(rest) = tilde_suffix(value) else {
        return Ok(PathBuf::from(value));
    };
    let rest = rest.trim_start_matches('/');
    let home = env::home_dir().context("cannot expand `~`: no home directory")?;
    Ok(if rest.is_empty() {
        home
    } else {
        home.join(rest)
    })
}

/// A configured directory: empty means `<agent_dir>/<default>`; `~` expands to the home directory;
/// an absolute path is used as written and a relative one is taken under `agent_dir`. `setting`
/// names the key an error message mentions, and `default` is unused when `configured` is set.
pub fn resolve_under(
    agent_dir: &Path,
    configured: &str,
    default: &str,
    setting: &str,
) -> Result<PathBuf> {
    if configured.is_empty() {
        return Ok(agent_dir.join(default));
    }
    let expanded = expand_tilde(configured)
        .with_context(|| format!("{setting} starts with ~ but no home directory is known"))?;
    Ok(if expanded.is_absolute() {
        expanded
    } else {
        agent_dir.join(expanded)
    })
}

/// The upstream `resolveToCwd`: `expand_path`, then resolved against `cwd` when relative. `.` and `..`
/// are resolved lexically, without touching the filesystem.
pub fn resolve_to_cwd(input: &str, cwd: &Path) -> Result<PathBuf> {
    let expanded = expand_path(input)?;
    Ok(lexical_normalize(&cwd.join(expanded)))
}

/// The upstream `resolveReadPath`: the resolved path if it exists. Otherwise the first macOS spelling
/// variant that exists, tried in upstream order: AM/PM separator, NFD, curly apostrophe, and NFD with
/// curly apostrophe. Falls back to the resolved path when none exists, so the caller reports the
/// missing file.
pub fn resolve_read_path(input: &str, cwd: &Path) -> Result<PathBuf> {
    let resolved = resolve_to_cwd(input, cwd)?;
    if resolved.exists() {
        return Ok(resolved);
    }

    let text = resolved.to_str().context("path is not valid UTF-8")?;
    let screenshot_time = SCREENSHOT_TIME
        .replace_all(text, format!("{NARROW_NO_BREAK_SPACE}$1.").as_str())
        .into_owned();
    let nfd: String = text.nfd().collect();
    let curly = text.replace('\'', CURLY_APOSTROPHE);
    let nfd_curly = nfd.replace('\'', CURLY_APOSTROPHE);

    let variants = [screenshot_time, nfd, curly, nfd_curly];
    Ok(variants
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
        .unwrap_or(resolved))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineSpan {
    /// 1-indexed inclusive. `end: None` means through the last line.
    Range { start: u32, end: Option<u32> },
    /// The last `lines` lines of the file.
    Tail { lines: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub raw: bool,
    pub conflicts: bool,
    /// Empty and `raw` means the whole file, verbatim.
    pub spans: Vec<LineSpan>,
}

pub const SELECTOR_FORMS: &str =
    ":N, :LN, :N-M, :N..M, :N+K, :N-, :N.., :-N, comma lists, :conflicts, :raw, :raw:N-M";

/// Peels a trailing `:selector` off `input`. Returns `(input, None)` when the tail is not
/// selector-shaped, so a name like `a.txt:notes` stays whole. Callers pass a file path, or the
/// rest after `scheme://`; this never peels a scheme.
pub fn split_selector(input: &str) -> Result<(String, Option<Selector>)> {
    let parts: Vec<&str> = input.split(':').collect();
    let mut first = parts.len();
    while first > 1 && looks_like_selector(parts[first - 1]) {
        first -= 1;
    }
    if first == parts.len() {
        return Ok((input.to_string(), None));
    }
    let selector = parse_chunks(&parts[first..])?;
    Ok((parts[..first].join(":"), Some(selector)))
}

fn is_raw(chunk: &str) -> bool {
    chunk.eq_ignore_ascii_case("raw")
}

/// Whether a `:`-separated chunk has a line selector's shape: `raw`, `conflicts`, or digits with `, - + . L l`.
/// Shape only: a chunk with the shape may still fail to parse.
pub fn looks_like_selector(chunk: &str) -> bool {
    if is_raw(chunk) || chunk.eq_ignore_ascii_case("conflicts") {
        return true;
    }
    chunk.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | 'L' | 'l'))
        && chunk
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '-' | '+' | '.' | 'L' | 'l'))
}

fn invalid(sel: &str, why: &str) -> anyhow::Error {
    anyhow!("invalid selector ':{sel}': {why}. Use {SELECTOR_FORMS}")
}

fn parse_chunks(chunks: &[&str]) -> Result<Selector> {
    if let [only] = chunks
        && only.eq_ignore_ascii_case("conflicts")
    {
        return Ok(Selector {
            raw: false,
            conflicts: true,
            spans: Vec::new(),
        });
    }
    let (raw, range) = match chunks {
        [only] if is_raw(only) => (true, None),
        [only] => (false, Some(*only)),
        [a, b] if is_raw(a) && !is_raw(b) => (true, Some(*b)),
        [a, b] if is_raw(b) && !is_raw(a) => (true, Some(*a)),
        _ => {
            return Err(invalid(
                &chunks.join(":"),
                "expected one range or tail, optionally with raw",
            ));
        }
    };
    Ok(Selector {
        raw,
        conflicts: false,
        spans: range
            .map(|value| parse_spans(value, raw))
            .transpose()?
            .unwrap_or_default(),
    })
}

/// Numbers start at 1, for line numbers and for counts.
fn at_least_one(s: &str, elem: &str) -> Result<u32> {
    let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match s.parse::<u32>() {
        Ok(n) if digits && n >= 1 => Ok(n),
        _ => Err(invalid(elem, "numbers start at 1")),
    }
}

fn parse_spans(chunk: &str, raw: bool) -> Result<Vec<LineSpan>> {
    if let Some(count) = chunk.strip_prefix('-') {
        let lines = at_least_one(count, chunk)?;
        return Ok(vec![LineSpan::Tail { lines }]);
    }
    let elems: Vec<&str> = chunk.split(',').collect();
    let pin_bare = raw || elems.len() > 1;
    let ranges = elems
        .into_iter()
        .map(|elem| parse_elem(elem, pin_bare))
        .collect::<Result<Vec<_>>>()?;
    Ok(merge_ranges(ranges))
}

/// One comma-list element as `(start, end)`. A bare number is through EOF alone, or that one
/// line when it sits inside a comma list.
fn parse_elem(elem: &str, pin_bare: bool) -> Result<(u32, Option<u32>)> {
    let elem = elem.strip_prefix(['L', 'l']).unwrap_or(elem);
    let Some(i) = elem.find(['-', '+', '.']) else {
        let n = at_least_one(elem, elem)?;
        return Ok((n, pin_bare.then_some(n)));
    };
    let start = at_least_one(&elem[..i], elem)?;
    let tail = if elem.as_bytes()[i] == b'.' {
        elem[i..]
            .strip_prefix("..")
            .ok_or_else(|| invalid(elem, "expected .."))?
    } else {
        &elem[i + 1..]
    };
    let tail = tail.strip_prefix(['L', 'l']).unwrap_or(tail);
    if elem.as_bytes()[i] == b'+' {
        let count = at_least_one(tail, elem)?;
        let end = start
            .checked_add(count - 1)
            .ok_or_else(|| invalid(elem, "range overflows"))?;
        return Ok((start, Some(end)));
    }
    if tail.is_empty() {
        return Ok((start, None));
    }
    let end = at_least_one(tail, elem)?;
    if end < start {
        return Err(invalid(elem, "end must be >= start"));
    }
    Ok((start, Some(end)))
}

/// Sorts and merges adjacent or overlapping ranges. An open-ended range absorbs what follows.
fn merge_ranges(mut ranges: Vec<(u32, Option<u32>)>) -> Vec<LineSpan> {
    ranges.sort_by_key(|r| r.0);
    let mut merged: Vec<(u32, Option<u32>)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            match last.1 {
                None => continue,
                Some(last_end) if start <= last_end.saturating_add(1) => {
                    last.1 = end.map(|e| last_end.max(e));
                    continue;
                }
                Some(_) => {}
            }
        }
        merged.push((start, end));
    }
    merged
        .into_iter()
        .map(|(start, end)| LineSpan::Range { start, end })
        .collect()
}

/// Removes `.` and `..` components without reading the filesystem, as Node's `path.resolve` does.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other),
        }
    }
    out
}

/// `path` with its links followed and its nearest existing ancestor canonicalized; the missing rest
/// is kept as spelled. What exists takes the spelling on disk, so on a case-insensitive filesystem
/// the result compares with a canonical root.
pub fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let path = follow_links(path);
    let mut existing = path.as_path();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return rest.iter().rev().fold(real, |acc, name| acc.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.clone(),
        }
    }
}

/// `path` with every symlink on it replaced by its target, a dangling one too, taking `..` in a
/// target from where the walk stands, as the OS does. A link met again is not followed by name, so
/// a loop ends.
fn follow_links(path: &Path) -> PathBuf {
    let parts = |path: &Path| -> Vec<OsString> {
        path.components().rev().map(|part| part.as_os_str().to_owned()).collect()
    };
    let mut todo = parts(path);
    let mut seen = HashSet::new();
    let mut out = PathBuf::new();
    while let Some(part) = todo.pop() {
        if part == Component::CurDir.as_os_str() {
            continue;
        }
        if part == Component::ParentDir.as_os_str() {
            out.pop();
            continue;
        }
        out.push(part);
        let Ok(link) = out.read_link() else {
            continue;
        };
        if seen.insert(out.clone()) {
            out.pop();
            todo.extend(parts(&link));
        } else if let Ok(real) = out.canonicalize() {
            out = real;
        }
    }
    out
}

/// Resolves `rel` under `cwd` and refuses a path that leaves it, judged after `expand_path`.
///
/// A relative path that climbs out with `..`, or that reaches outside once its nearest existing
/// ancestor is canonicalized, fails with `path escapes cwd: <rel>`, naming `rel` as the caller
/// passed it. So does a symlink inside `cwd` that redirects a path outside it, whether its target
/// exists or not. An absolute path is resolved and judged by containment.
/// Source: old Frank's `resolve_inside` and `pinned_path` in
/// `crates/frank_file_tools/src/lib.rs` at earlier Frank release `362917b0`.
pub fn pin_relative(cwd: &Path, rel: &str) -> Result<PathBuf> {
    pin_expanded(cwd, &expand_path(rel)?, rel)
}

/// `pin_relative` on an already expanded path, reporting a refusal against `shown`, the argument
/// as the caller passed it. A missing parent directory is not a refusal: the path is judged by its
/// nearest existing ancestor and returned lexically, so the caller can create the rest.
fn pin_expanded(cwd: &Path, target: &Path, shown: &str) -> Result<PathBuf> {
    let root = cwd
        .canonicalize()
        .context("cannot resolve the working directory")?;
    let resolved = resolve_inside(&root, target, shown)?;
    refuse_symlink_escape(&root, &resolved, shown)?;
    Ok(resolved)
}

fn resolve_inside(root: &Path, target: &Path, shown: &str) -> Result<PathBuf> {
    if target.as_os_str().is_empty() {
        bail!("empty path");
    }
    let lexical = normalize_lexical(root, target);
    if !target.is_absolute() && !inside(root, &lexical) {
        bail!("path escapes cwd: {shown}");
    }
    let Some(ancestor) = nearest_existing(&lexical) else {
        bail!("parent does not exist: {shown}");
    };
    let canonical = ancestor.canonicalize()?;
    if !inside(root, &canonical) {
        bail!("path escapes cwd: {shown}");
    }
    if ancestor != lexical && canonical.is_file() {
        bail!("path escapes cwd: {shown}");
    }
    if target.is_absolute() {
        let rest = lexical.strip_prefix(&ancestor).unwrap_or(Path::new(""));
        return Ok(canonical.join(rest));
    }
    Ok(lexical)
}

/// Refuses a path whose final component is a symlink that leads outside `root`. The whole chain is
/// followed as the writer follows it, also when the file it names does not exist yet, and a link
/// loop is refused.
fn refuse_symlink_escape(root: &Path, path: &Path, shown: &str) -> Result<()> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !metadata.file_type().is_symlink() {
        return Ok(());
    }
    let resolved = crate::durable_write::resolve_write_target(path)
        .with_context(|| format!("resolving {shown}"))?;
    if !inside(root, &resolved) {
        bail!("path escapes cwd: {shown}");
    }
    Ok(())
}

/// Lexical join of `target` under `base`: `.` dropped, `..` pops. An absolute input is normalized
/// from the filesystem root rather than joined.
fn normalize_lexical(base: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        return normalize_absolute(target);
    }
    let mut out = base.to_path_buf();
    for component in target.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn nearest_existing(path: &Path) -> Option<PathBuf> {
    let mut current = path;
    loop {
        if current.exists() {
            return Some(current.to_path_buf());
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => return None,
        }
    }
}

/// Whether `path` is `root` or a descendant of it, compared lexically or after canonicalization.
pub fn inside(root: &Path, path: &Path) -> bool {
    path == root || path.starts_with(root)
}
