//! What a brief and its checkout say about where a lane may run: the absolute paths that keep it on
//! this machine, and the commit a lane on another machine starts from.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::lanes::git_peer::{self, path_name, path_runs};
use frank_settings::repos::identity;

#[derive(Clone)]
pub(super) struct RepoPath {
    shown: String,
    relative: PathBuf,
}

/// The temporary roots themselves never keep a lane here: every machine has a scratch directory, so
/// naming one says nothing about where the lane must run. `/private/tmp` is macOS's `/tmp`; a Linux
/// peer lacks that name, but its `/tmp` serves the same purpose and nothing of this machine's is needed.
const SHARED_TEMP_ROOTS: &[&str] = &["/tmp", "/private/tmp"];

/// Wrappers stripped from a word before it is compared with a prohibition cue or filler word.
const PROHIBITION_WRAP: &[char] = &[
    '`', '\'', '"', '(', ')', '[', ']', '{', '}', '<', '>', '*', ',', ':',
];

/// The words that open a prohibition, each cue's words last first.
const PROHIBITION_CUES: &[&[&str]] = &[
    &["edit", "never"],
    &["touch", "not", "do"],
    &["read-only"],
    &["modify", "not", "do"],
    &["write", "not", "must"],
];

/// Words that may stand between a cue and the path it prohibits. Other paths may too.
const PROHIBITION_FILLER: &[&str] = &[
    "and",
    "or",
    "nor",
    "the",
    "a",
    "file",
    "files",
    "directory",
    "dir",
    "folder",
    "path",
    "at",
    "in",
    "to",
    "of",
    "under",
    "any",
    "anything",
];

/// Resolve even the existing prefix of an output the lane has yet to create.
fn resolved(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(mut root) = ancestor.canonicalize() {
            if ancestor != path && let Ok(rest) = path.strip_prefix(ancestor) {
                root.push(rest);
            }
            return root;
        }
    }
    path.to_path_buf()
}

/// One path mention: the decoded filesystem name, the byte offset and length of its path spelling
/// in the brief run, and whether the run was a `file:` URI (whose rewrite stays percent-encoded).
struct BriefPath<'a> {
    name: Cow<'a, str>,
    prefix: usize,
    len: usize,
    uri: bool,
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(text: &str) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
        {
            out.push(hi * 16 + lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Keep the URI scheme, query, fragment and `:line` outside the path span replaced on a peer.
/// A `file://host` authority isn't a local path; a scheme-only `file:rel` URI is a relative path.
fn brief_path(run: &str) -> BriefPath<'_> {
    if let Some(rest) = run.strip_prefix("file:") {
        let path = match rest.strip_prefix("//") {
            Some(after) if after.starts_with('/') => Some(after),
            Some(_) => None,
            None => Some(rest),
        };
        if let Some(path) = path.filter(|path| !path.is_empty()) {
            let raw = path.split_once(['?', '#']).map_or(path, |(name, _)| name);
            let raw = path_name(raw);
            if !raw.is_empty() {
                return BriefPath {
                    name: Cow::Owned(percent_decode(raw)),
                    prefix: run.len() - path.len(),
                    len: raw.len(),
                    uri: true,
                };
            }
        }
    }
    let name = path_name(run);
    BriefPath { name: Cow::Borrowed(name), prefix: 0, len: name.len(), uri: false }
}

/// Whether `name` looks like a path name this file accepts: it contains `/` or `.` and is not only
/// those characters.
fn path_name_like(name: &str) -> bool {
    name.contains(['/', '.']) && !name.trim_matches(['/', '.']).is_empty()
}

/// What the brief's named paths ask of this machine, in brief order.
struct NamedPaths {
    /// Every named path that keeps the lane here. Auto-placement stays here on any of them.
    local: Vec<String>,
    /// The part of `local` that is uncommitted repository work. An explicit placement refuses these.
    refusable: Vec<String>,
    /// The part of `local` that git ignores in the sending checkout. The peer is told each is not in its checkout.
    ignored: Vec<String>,
    paths: Vec<RepoPath>,
}

/// Local state wins even when the agent's own workspace happens to be a git worktree.
/// Only clean, committed inputs in mapped repositories may travel. A checkout root by itself
/// identifies a repository; it does not ask for unrelated local edits anywhere below that root.
fn machine_local_path(
    cwd: &Path,
    brief: &str,
    agent_dir: &Path,
    source_root: &Path,
    origin: &str,
    base: &str,
    selected: bool,
) -> NamedPaths {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let agent = resolved(agent_dir);
    let lanes = resolved(source_root);
    let main = frank_rpc::project::project_root(cwd);
    let mut repositories = BTreeMap::new();
    let mut local = Vec::new();
    let mut refusable = Vec::new();
    let mut ignored = Vec::new();
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    let mut consumed = 0;
    for word in brief.split_whitespace() {
        let offset = word.as_ptr() as usize - brief.as_ptr() as usize;
        if offset < consumed { continue }
        let mut future = None;
        let found = path_runs(&brief[offset..], |run, whole| {
            let bp = brief_path(run);
            let name = bp.name.as_ref();
            if !path_name_like(name) {
                return ControlFlow::Continue(());
            }
            // A trailing slash makes lstat/stat follow a symlink to a directory; strip it so
            // the named entry itself is checked for a link. Expand home first so bare "~/" is $HOME.
            let (fs_name, path) = match name.strip_prefix("~/") {
                Some(rest) => {
                    let rest = rest.trim_end_matches('/');
                    let path = match home.as_ref() {
                        Some(home) if rest.is_empty() => home.clone(),
                        Some(home) => home.join(rest),
                        None => PathBuf::from(name.trim_end_matches('/')),
                    };
                    (name, path)
                }
                None => {
                    let trimmed = name.trim_end_matches('/');
                    let fs_name = if trimmed.is_empty() { name } else { trimmed };
                    (fs_name, cwd.join(fs_name))
                }
            };
            if !whole && (!path.exists() || path.is_dir()) {
                return ControlFlow::Continue(());
            }
            if path.exists() || path.is_symlink() {
                return ControlFlow::Break((name.to_owned(), path));
            }
            if path.starts_with(cwd) && Path::new(fs_name).is_relative() && !fs_name.starts_with("~/") {
                let other = main.join(fs_name);
                if other.exists() || other.is_symlink() {
                    return ControlFlow::Break((name.to_owned(), other));
                }
            }
            if fs_name.starts_with('/') || fs_name.starts_with("~/") {
                future = Some((name.to_owned(), path));
            }
            ControlFlow::Continue(())
        });
        let Some((shown, path)) = found.or(future) else { continue };
        consumed = offset + word.len() - word.trim_start_matches(git_peer::PATH_LEAD).len() + shown.len();
        if prohibited(&brief[..offset]) || !seen.insert(shown.clone())
            || SHARED_TEMP_ROOTS.iter().any(|temp| path == Path::new(temp))
        {
            continue;
        }
        if !path.is_absolute() {
            local.push(shown);
            continue;
        }
        // Resolving a link would check only its target, so resolve its folder and judge the named
        // entry there. The owner search starts at that folder, because `is_dir` follows the link.
        let link = path.is_symlink();
        let absolute = match (path.parent(), path.file_name()) {
            (Some(folder), Some(name)) if link => resolved(folder).join(name),
            _ => resolved(&path),
        };
        let owner = absolute.ancestors().skip(usize::from(link)).find(|dir| dir.is_dir())
            .and_then(crate::lane_workspace::repo_place);
        // Only the linked checkout at <lanes>/<id>/wt is code, not the rest of the agent.
        if (under(&path, agent_dir) || under(&absolute, &agent))
            && !owner.as_ref().is_some_and(|(root, _)| {
                root.ends_with("wt") && root.parent().and_then(Path::parent) == Some(lanes.as_path())
                    && root.join(".git").is_file()
            })
        {
            local.push(shown);
            continue;
        }
        let Some((root, _)) = owner else {
            if link || path.exists() || home.as_deref().is_some_and(|h| under(&path, h) || under(&absolute, &resolved(h))) {
                local.push(shown);
            }
            continue;
        };
        // Only the selected base travels. A mapping for another repository does not
        // establish its contents, and this checkout's HEAD need not be the selected base.
        let same_repo = repositories.entry(root.clone()).or_insert_with(|| {
            git_peer::origin(&root).is_ok_and(|url| {
                url == origin || identity(&url).is_some_and(|id| Some(id) == identity(origin))
            })
        });
        let Ok(relative) = absolute.strip_prefix(&root) else {
            local.push(shown);
            continue;
        };
        // A link in a relative path's directory components would also disappear when
        // canonicalized, yet the unchanged relative spelling would still need it.
        let via_link = path.strip_prefix(&root).is_ok_and(|named| {
            named.ancestors().skip(1).any(|parent| root.join(parent).is_symlink())
        });
        if !*same_repo || via_link {
            local.push(shown);
        } else if link || git_peer::path_not_committed(&root, relative, base, selected) {
            // Even a tracked, unchanged link can point at a machine-specific absolute path, so a link
            // always stays local; only its own uncommitted entry is refusable.
            if git_peer::uncommitted(&root, relative) {
                refusable.push(shown.clone());
            } else if git_peer::ignored(&root, relative) {
                ignored.push(shown.clone());
            }
            local.push(shown);
        } else if shown.starts_with('/') || shown.starts_with("~/") || !absolute.starts_with(cwd)
            || Path::new(&shown).components().any(|part| part == Component::ParentDir)
        {
            paths.push(RepoPath { shown, relative: relative.to_path_buf() });
        }
    }
    NamedPaths { local, refusable, ignored, paths }
}

pub(super) enum TreeCheck {
    Invalid,
    NoLandedBase(String),
    /// A named path keeps the lane here. `local` holds every such path, which auto-placement stays for.
    /// An explicit placement refuses `refusable`, and with none of them starts from `checked`.
    MachineLocal { local: Vec<String>, refusable: Vec<String>, checked: Checked },
    Ready(Checked),
}

/// All candidates for one spawn use this same commit, including after a peer refuses.
#[derive(Clone)]
pub(in crate::lanes::runtime) struct Checked {
    pub origin: String,
    pub base: String,
    pub(super) paths: Vec<RepoPath>,
    /// Named files git ignores in the sending checkout. The peer's brief says each is not in its checkout.
    pub(super) ignored: Vec<String>,
}

/// Marks a target-repository root in a translated brief until the receiver substitutes its worktree.
const REPO_ROOT_MARKER: &str = "@__FRANK_REPO_ROOT__";

/// Translate each movable mention to a unique repository-root marker plus its relative path (the
/// bare marker for the root itself, and `file:<marker>/percent-encoded-relative` for a `file:` URI).
/// Keeping the marker lets the receiver substitute its worktree root absolutely without rewriting
/// cwd-relative inputs such as `./check.sh` or `Makefile`. Query/fragment/`:line` suffixes, wrappers
/// and spacing stay unchanged.
pub(super) fn translate(text: String, paths: &[RepoPath]) -> String {
    if paths.is_empty() {
        return text;
    }

    const SCHEME_LEN: usize = "file:".len();
    let mut result = String::new();
    let mut copied = 0;
    for word in text.split_whitespace() {
        let offset = word.as_ptr() as usize - text.as_ptr() as usize;
        if offset < copied { continue }
        let matched = path_runs(&text[offset..], |run, whole| {
            let bp = brief_path(run);
            if !whole && Path::new(bp.name.as_ref()).is_absolute() && !Path::new(bp.name.as_ref()).is_file() {
                return ControlFlow::Continue(());
            }
            match paths.iter().find(|path| path.shown == bp.name.as_ref()) {
                Some(path) => {
                    let start = run.as_ptr() as usize - text.as_ptr() as usize;
                    let (begin, end) = if bp.uri {
                        (start + SCHEME_LEN, start + bp.prefix + bp.len)
                    } else {
                        (start + bp.prefix, start + bp.prefix + bp.len)
                    };
                    ControlFlow::Break((path, begin, end, bp.uri))
                }
                None => ControlFlow::Continue(()),
            }
        });
        let Some((path, begin, end, uri)) = matched else { continue };
        if begin < copied || prohibited(&text[..offset]) { continue }
        let replacement = if uri {
            if path.relative.as_os_str().is_empty() {
                REPO_ROOT_MARKER.to_owned()
            } else {
                format!(
                    "{REPO_ROOT_MARKER}/{}",
                    percent_encode(&path.relative.to_string_lossy())
                )
            }
        } else if path.relative.as_os_str().is_empty() {
            REPO_ROOT_MARKER.to_owned()
        } else {
            format!("{REPO_ROOT_MARKER}/{}", path.relative.to_string_lossy())
        };
        result.push_str(&text[copied..begin]);
        result.push_str(&replacement);
        copied = end;
    }
    result.push_str(&text[copied..]);
    result
}

/// Substitute the receiver's worktree root `tree` for every marker `translate` wrote. `file:` URIs
/// get a percent-encoded `file://<tree>` root (`file:///<encoded wt>/...`) so the read tool resolves
/// them. Plain paths get the absolute worktree root when it has no whitespace; when it contains
/// whitespace, a lane whose cwd is inside `tree` gets `.` at `tree` or relative parent segments
/// (`..` joined by `/` for each level below) so no shell quotes are inserted, and a cwd outside
/// `tree` gets the shell-quoted absolute worktree root.
pub(in crate::lanes::runtime) fn from_repo_root(text: String, tree: &Path, cwd: &Path) -> String {
    if !text.contains(REPO_ROOT_MARKER) {
        return text;
    }
    let tree_text = tree.to_string_lossy();
    let uri_root = format!("file://{}", percent_encode(&tree_text));
    let plain_root = if tree_text.chars().any(char::is_whitespace) {
        match cwd.strip_prefix(tree) {
            Ok(relative) => {
                let depth = relative.components().count();
                if depth == 0 {
                    ".".to_owned()
                } else {
                    vec![".."; depth].join("/")
                }
            }
            Err(_) => frank_proc::shell_quote(&tree_text),
        }
    } else {
        tree_text.to_string()
    };
    text.replace(&format!("file:{REPO_ROOT_MARKER}"), &uri_root)
        .replace(REPO_ROOT_MARKER, &plain_root)
}

/// On receipt only the root changes. Match the same path starts as `translate` and
/// insist on a component boundary so a neighbouring checkout is never redirected.
/// A `file:` URI matches its decoded checkout prefix and substitutes a percent-encoded root.
pub(in crate::lanes::runtime) fn in_worktree(text: String, checkout: &Path, tree: &Path) -> String {
    let checkout = checkout.to_string_lossy();
    let root = checkout.trim_end_matches('/');
    if root.is_empty() || (!text.contains(root) && !text.contains("file:")) {
        return text;
    }
    let tree_text = tree.to_string_lossy();
    let encoded_tree = percent_encode(&tree_text);
    let mut result = String::new();
    let mut copied = 0;
    for word in text.split_whitespace() {
        let offset = word.as_ptr() as usize - text.as_ptr() as usize;
        if offset < copied { continue }
        let bare = word.trim_start_matches(git_peer::PATH_LEAD);
        let bp = brief_path(bare);
        let begin = offset + word.len() - bare.len() + bp.prefix;
        if bp.uri {
            let Some(rest) = bp.name.strip_prefix(root) else { continue };
            if !rest.is_empty() && !rest.starts_with('/') {
                continue;
            }
            if prohibited(&text[..offset]) { continue }
            let raw_path = &text[begin..begin + bp.len];
            let raw_path = raw_path.trim_end_matches(['`', '\'', '"']);
            let rest = rest.trim_end_matches(['`', '\'', '"']);
            result.push_str(&text[copied..begin]);
            result.push_str(&encoded_tree);
            result.push_str(&percent_encode(rest));
            copied = begin + raw_path.len();
            continue;
        }
        let Some(rest) = text[begin..].strip_prefix(root) else { continue };
        // Only a '/' boundary or the end of the path name itself follows the root: whitespace
        // inside a quoted path such as "/srv/frank archive/x" belongs to a different name.
        let whole_root = path_runs(&text[offset..], |run, whole| {
            if whole && brief_path(run).name.as_ref() == root {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }).is_some();
        if !rest.starts_with('/') && !whole_root {
            continue;
        }
        if prohibited(&text[..offset]) { continue }
        result.push_str(&text[copied..begin]);
        result.push_str(&tree_text);
        copied = begin + root.len();
    }
    result.push_str(&text[copied..]);
    result
}

pub(super) fn tree_check(
    cwd: &Path,
    brief: &str,
    agent_dir: &Path,
    source_root: &Path,
    fetch_timeout: Duration,
    start: Option<String>,
) -> TreeCheck {
    let Ok(origin) = git_peer::origin(cwd) else { return TreeCheck::Invalid };
    let selected = start.is_some();
    let base = match start.map_or_else(|| placed_base(cwd, source_root, fetch_timeout), Ok) {
        Ok(base) => base,
        Err(message) => return TreeCheck::NoLandedBase(message),
    };
    let NamedPaths { local, refusable, ignored, paths } =
        machine_local_path(cwd, brief, agent_dir, source_root, &origin, &base, selected);
    let checked = Checked { origin, base, paths, ignored };
    if local.is_empty() {
        TreeCheck::Ready(checked)
    } else {
        TreeCheck::MachineLocal { local, refusable, checked }
    }
}

pub(super) fn placed_base(
    cwd: &Path,
    source_root: &Path,
    fetch_timeout: Duration,
) -> Result<String, String> {
    let (repo, _) = crate::lane_workspace::repo_place(cwd).ok_or("not a git repo")?;
    crate::lane_workspace::resolve_placed_base(&repo, source_root, fetch_timeout).map_err(|e| e.to_string())
}

/// The stay reason for a brief whose `paths` keep its lane here. `over` is the local load sentence.
pub(super) fn stay_reason(over: &str, paths: &[String]) -> String {
    let what = if paths.len() > 1 { "paths" } else { "a path" };
    format!(
        "{over}; the brief names {}, {what} only this machine holds",
        paths.join(", ")
    )
}

/// Whether the clause that ends `before`, the brief's text up to a path, prohibits that path.
fn prohibited(before: &str) -> bool {
    let clause_start = ["\n", ";", ". ", "! ", "? "]
        .iter()
        .filter_map(|end| before.rfind(end).map(|at| at + end.len()))
        .max()
        .unwrap_or(0);
    let words = before[clause_start..]
        .split_whitespace()
        .rev()
        .map(|word| word.trim_matches(PROHIBITION_WRAP))
        .skip_while(|word| {
            word.is_empty()
                || word.starts_with('/')
                || word.starts_with("~/")
                || PROHIBITION_FILLER
                    .iter()
                    .any(|filler| word.eq_ignore_ascii_case(filler))
        });
    PROHIBITION_CUES.iter().any(|cue| {
        let mut words = words.clone();
        cue.iter().all(|part| {
            words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case(part))
        }) && !(cue[0] == "read-only"
            && words.find(|word| !word.is_empty()).is_some_and(|word| {
                word.starts_with('/')
                    || word.starts_with("~/")
                    || path_name_like(word)
                    || word.eq_ignore_ascii_case("is")
                    || word.eq_ignore_ascii_case("are")
            }))
    })
}

/// Whether `path` lies under `dir`, by path component. A root with no parent, such as `/`, holds
/// nothing: every absolute path would otherwise match it.
fn under(path: &Path, dir: &Path) -> bool {
    dir.parent().is_some() && path.starts_with(dir)
}
