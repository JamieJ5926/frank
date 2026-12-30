//! The read-only lane's git allowance: a git command may run when the repository it really acts
//! on lies in the lane's own scratch folder, or in a folder under a temp root (`/tmp`,
//! `/private/tmp`, minus the reserved names), and it is not a push. Where the repository is comes
//! from the resolved path of its git directory, its common dir and any linked worktree's `.git`
//! file, not from the words in the command: a scratch checkout whose `.git` points back into a
//! project checkout resolves outside the allowed roots and is refused. Every other git line is
//! left to the word-based rules in [`super::shell_guard`].

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::dot_git;
use super::shell_guard::harmless_setting;

/// The programs whose own words change the directory later segments of the line run in.
const CWD_CHANGERS: &[&str] = &[
    "pushd", "popd", "source", ".", "eval", "builtin", "exec", "env", "command", "nohup", "time",
    "sh", "bash", "zsh", "dash", "ksh", "fish", "xargs", "find", "sudo", "doas",
];

/// The options `git init` may take here; an option that names another path or a program is refused.
const INIT_OPTIONS: &[&str] = &["-q", "--quiet", "--bare"];

/// The flag options `git clone` may take here.
const CLONE_FLAGS: &[&str] = &[
    "-q", "--quiet", "-n", "--no-checkout", "--bare", "--single-branch", "--no-single-branch",
    "--no-tags", "--local", "--shared", "--no-hardlinks",
];

/// The value options `git clone` may take here; each value is a branch, depth or remote name.
const CLONE_VALUE_OPTIONS: &[&str] = &["-b", "--branch", "--depth", "-o", "--origin"];

/// The local git ops a read-only lane may run inside its own scratch repository. An op not listed
/// is judged by the word-based rules as before (a listed read op still passes everywhere).
const LOCAL_OPS: &[&str] = &[
    "add", "am", "apply", "archive", "bisect", "blame", "branch", "bundle", "cat-file",
    "check-ignore", "checkout", "cherry", "cherry-pick", "clean", "clone", "commit", "commit-tree",
    "config", "count-objects", "describe", "diff", "diff-files", "diff-index", "diff-tree",
    "fetch", "for-each-ref", "format-patch", "fsck", "gc", "grep", "hash-object", "help", "init",
    "ls-files", "ls-remote", "ls-tree", "merge", "merge-base", "mktag", "mktree", "mv",
    "name-rev", "notes", "pack-refs", "patch-id", "prune", "pull", "range-diff", "read-tree",
    "rebase", "reflog", "remote", "reset", "restore", "rev-list", "rev-parse", "revert", "rm",
    "show", "show-branch", "show-ref", "shortlog", "stash", "status", "submodule", "switch",
    "symbolic-ref", "tag", "update-index", "update-ref", "var", "verify-commit", "verify-tag",
    "whatchanged", "worktree", "write-tree",
];

/// One word of a segment after the shell's quoting, with `$FRANK_SCRATCH` expanded. `opaque` is a
/// word that held another expansion (or a quoting form this reader does not resolve): it is fine
/// as a commit message but never as a command, an option or a path.
struct Word {
    text: String,
    opaque: bool,
}

/// The allowed repository roots, resolved. `own` is the checkout the lane itself works in (its
/// worktree, or the project directory it runs in): a repository there is never allowed, even when
/// it sits under a temp root, because that checkout is what the lane is there to inspect.
struct Roots {
    scratch: Option<PathBuf>,
    own: Option<PathBuf>,
}

impl Roots {
    fn new(scratch: Option<&Path>, own: Option<&Path>) -> Roots {
        // The scratch folder and the lane folder it sits in must each be a real folder, not a
        // symlink: a link that replaces either would lead the "scratch" root outside the lane.
        let scratch = scratch
            .filter(|path| real_dir(path) && path.parent().is_some_and(real_dir))
            .and_then(|path| path.canonicalize().ok());
        let own = own.and_then(|path| path.canonicalize().ok());
        Roots { scratch, own }
    }

    /// Whether `path`, resolved through symlinks on its existing prefix, lies in the lane's own
    /// scratch folder or under a temp root, below its first folder and not in a reserved one, and
    /// not in or around the lane's own checkout (`own` itself, a folder in it, or an ancestor of
    /// it, so a repository rooted above a cwd inside the checkout is excluded too).
    fn contains(&self, path: &Path) -> bool {
        if let Some(own) = self.own.as_ref() {
            if path.starts_with(own) {
                return false;
            }
            let in_scratch = self
                .scratch
                .as_ref()
                .is_some_and(|scratch| path == scratch || path.starts_with(scratch));
            if own.starts_with(path) && !in_scratch {
                return false;
            }
        }
        self.scratch
            .as_ref()
            .is_some_and(|scratch| path.starts_with(scratch))
            || frank_runtime::write_scope::under_temp_folder(path)
    }
}

fn real_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

/// `path` with its longest existing prefix canonicalised (links followed) and the rest appended as
/// plain names. `None` when a `..` or `.` would have to be appended to a path that does not exist,
/// or the path has no existing ancestor at all.
fn resolved(path: &Path) -> Option<PathBuf> {
    let mut probe = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(real) = probe.canonicalize() {
            let mut out = real;
            for name in tail.iter().rev() {
                if name == "." || name == ".." {
                    return None;
                }
                out.push(name);
            }
            return Some(out);
        }
        let name = probe.file_name()?.to_os_string();
        tail.push(name);
        if !probe.pop() {
            return None;
        }
    }
}

/// `word` resolved against `base`, as a path the shell would hand git.
fn resolve_word(base: &Path, word: &str) -> Option<PathBuf> {
    let path = Path::new(word);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    resolved(&joined)
}

/// `text` split into the words the shell hands the program: quotes removed, single-quoted text
/// taken literally, `$FRANK_SCRATCH` and `${FRANK_SCRATCH}` expanded, any other expansion marking
/// its word opaque, and globs, backticks, command substitutions, escapes and control blanks
/// refused (`None`). `scratch` is the path `FRANK_SCRATCH` holds in the lane's shell.
fn words_of(text: &str, scratch: &Path) -> Option<Vec<Word>> {
    let scratch = scratch.to_string_lossy();
    let mut words = Vec::new();
    let mut word = Word {
        text: String::new(),
        opaque: false,
    };
    let mut started = false;
    let mut chars = text.chars().peekable();
    let flush = |words: &mut Vec<Word>, word: &mut Word, started: &mut bool| {
        if std::mem::take(started) {
            words.push(Word {
                text: std::mem::take(&mut word.text),
                opaque: std::mem::take(&mut word.opaque),
            });
        }
    };
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => flush(&mut words, &mut word, &mut started),
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => word.text.push(ch),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            '\n' => {}
                            ch @ ('$' | '`' | '"' | '\\') => word.text.push(ch),
                            _ => return None,
                        },
                        '`' => return None,
                        '$' => push_expansion(&mut chars, &mut word, &scratch)?,
                        ch => word.text.push(ch),
                    }
                }
            }
            '$' => {
                started = true;
                push_expansion(&mut chars, &mut word, &scratch)?;
            }
            '\\' | '`' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '*' | '?' | '[' | ']' | '{'
            | '}' | '~' | '#' => return None,
            ch if ch.is_whitespace() || ch.is_control() => return None,
            ch => {
                started = true;
                word.text.push(ch);
            }
        }
    }
    flush(&mut words, &mut word, &mut started);
    Some(words)
}

/// Expand the `$` already taken from `chars` into `word`: `$FRANK_SCRATCH` / `${FRANK_SCRATCH}`
/// becomes `scratch`; another simple parameter expansion leaves the word opaque; anything bash
/// could split, quote or run is refused (`None`).
fn push_expansion(
    chars: &mut std::iter::Peekable<std::str::Chars>,
    word: &mut Word,
    scratch: &str,
) -> Option<()> {
    match chars.peek().copied()? {
        '{' => {
            chars.next();
            let mut name = String::new();
            loop {
                match chars.next()? {
                    '}' => break,
                    ch if ch.is_ascii_alphanumeric() || ch == '_' => name.push(ch),
                    _ => return None,
                }
            }
            if name == "FRANK_SCRATCH" {
                word.text.push_str(scratch);
            } else {
                word.opaque = true;
            }
        }
        ch if ch.is_ascii_alphabetic() || ch == '_' => {
            let mut name = String::new();
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    name.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            if name == "FRANK_SCRATCH" {
                word.text.push_str(scratch);
            } else {
                word.opaque = true;
            }
        }
        ch if ch.is_ascii_digit() || "?#$!@*-".contains(ch) => {
            chars.next();
            word.opaque = true;
        }
        '(' | '[' | '\'' | '"' => return None,
        // A `$` with no name after it is a literal `$` in bash.
        _ => word.text.push('$'),
    }
    Some(())
}

/// What earlier segments of the same command line made: a folder a plain `mkdir` created, or a
/// repository an allowed `git init`, `git clone` or `git worktree add` creates. A later segment
/// of the line may run in it though it does not exist yet when the line is read.
pub(super) struct Line {
    dirs: Vec<PathBuf>,
    repos: Vec<PathBuf>,
}

impl Line {
    pub(super) fn new() -> Line {
        Line {
            dirs: Vec::new(),
            repos: Vec::new(),
        }
    }

    /// A folder the line makes with `mkdir`: it can be entered, but it is not a repository.
    fn note_dir(&mut self, path: PathBuf) {
        self.dirs.push(path);
    }

    /// A folder an allowed `git init`, `git clone` or `git worktree add` makes a repository in.
    fn note_repo(&mut self, path: PathBuf) {
        self.dirs.push(path.clone());
        self.repos.push(path);
    }

    /// Whether `path` is one of those folders or lies inside one.
    fn has_dir(&self, path: &Path) -> bool {
        self.dirs
            .iter()
            .any(|made| path == made.as_path() || path.starts_with(made))
    }

    /// Whether `path` is a repository folder the line made, or lies inside one.
    fn has_repo(&self, path: &Path) -> bool {
        self.repos
            .iter()
            .any(|made| path == made.as_path() || path.starts_with(made))
    }
}

/// Track the directory later segments of the line start in: a plain `cd <dir>` sets it from the
/// resolved target; any segment that could change it another way clears it, so no later git
/// command is allowed on a stale directory.
pub(super) fn track_cwd(
    segment: &str,
    current: &mut Option<PathBuf>,
    scratch: Option<&Path>,
    own: Option<&Path>,
    line: &mut Line,
) {
    let Some(scratch) = scratch else {
        return;
    };
    let trimmed = segment.trim();
    let Some(words) = words_of(trimmed, scratch) else {
        // An unreadable segment can still be a `cd` written with a form this reader refuses.
        let first = trimmed.split_whitespace().next().unwrap_or("");
        if first == "cd" || CWD_CHANGERS.contains(&first) {
            *current = None;
        }
        return;
    };
    let Some(first) = words.first() else {
        return;
    };
    // An assignment or export of a variable that changes where git or the shell looks changes what
    // a later word means, and this reader cannot follow it: clear the directory for good.
    let assigns_env = |word: &Word| {
        word.text
            .split_once('=')
            .is_some_and(|(name, _)| is_tainting_name(name))
    };
    if first.opaque || words.iter().any(assigns_env) || sets_or_unsets_env(&words) {
        *current = None;
        return;
    }
    let name = first.text.as_str();
    // A plain `mkdir` with paths inside the allowance roots creates folders a later `cd` or
    // `git -C` in the same line may enter. Any other option or word is not followed.
    if name == "mkdir" {
        let roots = Roots::new(Some(scratch), own);
        if roots.scratch.is_some()
            && words.iter().skip(1).all(|word| !word.opaque)
            && let Some(base) = current.as_deref()
        {
            let made: Vec<PathBuf> = words
                .iter()
                .skip(1)
                .filter(|word| !word.text.starts_with('-'))
                .filter_map(|word| resolve_word(base, &word.text))
                .collect();
            if !made.is_empty() && made.iter().all(|path| roots.contains(path)) {
                for path in made {
                    line.note_dir(path);
                }
            }
        }
        return;
    }
    if name == "cd" {
        let Some(word) = words.get(1).filter(|_| words.len() == 2 && !words[1].opaque) else {
            *current = None;
            return;
        };
        let Some(base) = current.as_deref() else {
            *current = None;
            return;
        };
        let roots = Roots::new(Some(scratch), own);
        // A folder that exists is taken as resolved; one the line is about to make is accepted
        // when it lies inside the allowance roots.
        *current = resolve_word(base, &word.text).filter(|target| {
            target.is_dir() || line.has_dir(target) || (roots.scratch.is_some() && roots.contains(target))
        });
    } else if CWD_CHANGERS.contains(&name) {
        *current = None;
    }
}

/// Whether `name` (the left side of an assignment, or a word after `export`/`unset`) names a
/// variable whose change could move git's repository or the shell's lookup.
fn is_tainting_name(name: &str) -> bool {
    name.starts_with("GIT_")
        || matches!(
            name,
            "PATH" | "IFS" | "BASH_ENV" | "ENV" | "FRANK_SCRATCH" | "TMPDIR" | "HOME"
        )
}

/// Whether the segment sets or unsets one of those variables by name (`unset GIT_DIR`,
/// `export FRANK_SCRATCH`).
fn sets_or_unsets_env(words: &[Word]) -> bool {
    let first = words.first().map(|word| word.text.as_str()).unwrap_or_default();
    matches!(
        first,
        "export" | "unset" | "declare" | "typeset" | "local" | "readonly"
    ) && words.iter().skip(1).any(|word| {
        let name = word.text.split_once('=').map_or(word.text.as_str(), |(name, _)| name);
        is_tainting_name(name)
    })
}

/// Whether `segment` is a git command whose repository really lies in the lane's own scratch
/// folder or in a folder under a temp root, and which is not a push. `current` is the directory
/// the shell reaches this segment in (`None` when unknown).
pub(super) fn git_allowed(
    segment: &str,
    current: &Option<PathBuf>,
    scratch: Option<&Path>,
    own: Option<&Path>,
    line: &mut Line,
) -> bool {
    let Some(scratch) = scratch else {
        return false;
    };
    let roots = Roots::new(Some(scratch), own);
    // A scratch folder that is a link, or missing, turns the allowance off entirely.
    if roots.scratch.is_none() {
        return false;
    }
    // The directory the shell reaches this segment in: a real folder, or one this line makes
    // inside the roots.
    let Some(dir) = current
        .as_deref()
        .and_then(resolved)
        .filter(|dir| dir.is_dir() || (line.has_dir(dir) && roots.contains(dir)))
    else {
        return false;
    };
    let Some(words) = words_of(segment.trim(), scratch) else {
        return false;
    };
    // An opaque word could expand into an option git reads, so no allowance is given for a
    // segment holding one; the word-based rules decide it as before.
    if words.iter().any(|word| word.opaque) {
        return false;
    }
    let Some(first) = words.first() else {
        return false;
    };
    if first.text != "git" {
        return false;
    }
    let mut dir = dir;
    let mut git_dir: Option<PathBuf> = None;
    let mut work_tree: Option<PathBuf> = None;
    let mut at = 1;
    let op_at = loop {
        let Some(word) = words.get(at) else {
            return false;
        };
        if word.opaque {
            return false;
        }
        let text = word.text.as_str();
        if !text.starts_with('-') {
            break at;
        }
        match text {
            "-C" => {
                let Some(value) = plain_arg(&words, at + 1) else {
                    return false;
                };
                let Some(target) = resolve_word(&dir, value) else {
                    return false;
                };
                if !(target.is_dir() || (line.has_dir(&target) && roots.contains(&target))) {
                    return false;
                }
                dir = target.canonicalize().unwrap_or(target);
                at += 2;
            }
            "--git-dir" => {
                let Some(value) = plain_arg(&words, at + 1) else {
                    return false;
                };
                let Some(path) = resolve_word(&dir, value) else {
                    return false;
                };
                git_dir = Some(path);
                at += 2;
            }
            "--work-tree" => {
                let Some(value) = plain_arg(&words, at + 1) else {
                    return false;
                };
                let Some(path) = resolve_word(&dir, value) else {
                    return false;
                };
                work_tree = Some(path);
                at += 2;
            }
            "-c" => {
                let Some(value) = plain_arg(&words, at + 1) else {
                    return false;
                };
                if !harmless_setting(value, true) {
                    return false;
                }
                at += 2;
            }
            "--bare" | "--no-pager" => at += 1,
            _ if text.starts_with("--git-dir=") => {
                let Some(path) = resolve_word(&dir, &text["--git-dir=".len()..]) else {
                    return false;
                };
                git_dir = Some(path);
                at += 1;
            }
            _ if text.starts_with("--work-tree=") => {
                let Some(path) = resolve_word(&dir, &text["--work-tree=".len()..]) else {
                    return false;
                };
                work_tree = Some(path);
                at += 1;
            }
            _ if text.starts_with("-C") && !text.starts_with("--") && text.len() > 2 => {
                let Some(target) = resolve_word(&dir, &text[2..]) else {
                    return false;
                };
                if !(target.is_dir() || (line.has_dir(&target) && roots.contains(&target))) {
                    return false;
                }
                dir = target.canonicalize().unwrap_or(target);
                at += 1;
            }
            _ => return false,
        }
    };
    let op = words[op_at].text.as_str();
    if matches!(op, "push" | "send-pack") {
        return false;
    }
    let args = &words[op_at + 1..];
    if !LOCAL_OPS.contains(&op) {
        return false;
    }
    match op {
        "init" => match init_target(args, &dir, &roots) {
            Some(target) if git_dir.is_none() && work_tree.is_none() => {
                line.note_repo(target);
                true
            }
            _ => false,
        },
        "clone" => match clone_target(args, &dir, &roots) {
            Some(target) if git_dir.is_none() && work_tree.is_none() => {
                line.note_repo(target);
                true
            }
            _ => false,
        },
        "worktree" => {
            let ok = repo_ok(&dir, &git_dir, &work_tree, &roots, line)
                && worktree_allowed(args, &dir, &git_dir, &work_tree, &roots, line);
            if ok
                && let Some(path) = worktree_new_path(args, &dir, &roots)
            {
                line.note_repo(path);
            }
            ok
        }
        "config" => config_allowed(args, &dir, &git_dir, &work_tree, &roots, line),
        "bundle" => {
            repo_ok(&dir, &git_dir, &work_tree, &roots, line)
                && bundle_allowed(args, &dir, &roots)
                && args_paths_allowed(args, &dir, &roots)
        }
        _ => {
            repo_ok(&dir, &git_dir, &work_tree, &roots, line)
                && args_paths_allowed(args, &dir, &roots)
        }
    }
}

/// The next word when it is plain (not opaque).
fn plain_arg<'a>(words: &'a [Word], at: usize) -> Option<&'a str> {
    let word = words.get(at)?;
    (!word.opaque).then_some(word.text.as_str())
}

/// Whether the repository `dir` acts in, or the one `--git-dir`/`--work-tree` names, resolves
/// wholly inside `roots`: its git directory, its common dir, any linked worktree's `.git` link and
/// its work tree.
fn repo_ok(
    dir: &Path,
    git_dir: &Option<PathBuf>,
    work_tree: &Option<PathBuf>,
    roots: &Roots,
    line: &Line,
) -> bool {
    if let Some(git_dir) = git_dir {
        if !roots.contains(git_dir) || !git_dir.is_dir() || !git_dirs_ok(git_dir, roots) {
            return false;
        }
        // Without `--work-tree`, git uses the starting directory as the work tree when `--git-dir`
        // is given, so it must lie inside too.
        let work = work_tree.as_deref().unwrap_or(dir);
        return roots.contains(work);
    }
    if let Some(work_tree) = work_tree
        && !roots.contains(work_tree)
    {
        return false;
    }
    // A folder this same line created (an allowed `git init`, `git clone`, `git worktree add` or
    // `mkdir` inside the roots) holds the repository, though its `.git` is not on disk yet when the
    // line is read.
    repository_in_roots(dir, roots) || (line.has_repo(dir) && roots.contains(dir))
}

/// Whether the repository discovered from `dir` lies inside `roots`: the work tree root and its
/// `.git` entry for a main checkout, or for a `.git` file the git dir it names and the common dir
/// under it, with a real linked worktree's admin-dir and back-pointer shape required.
fn repository_in_roots(dir: &Path, roots: &Roots) -> bool {
    let Ok(real) = dir.canonicalize() else {
        return false;
    };
    let Some(top) = real
        .ancestors()
        .find(|dir| dot_git(dir).symlink_metadata().is_ok())
    else {
        return false;
    };
    if !roots.contains(top) {
        return false;
    }
    let dot = dot_git(top);
    let Ok(meta) = dot.symlink_metadata() else {
        return false;
    };
    if meta.is_dir() {
        let Ok(git_dir) = dot.canonicalize() else {
            return false;
        };
        return roots.contains(&git_dir) && git_dirs_ok(&git_dir, roots);
    }
    if !meta.is_file() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&dot) else {
        return false;
    };
    let Some(link) = text.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let Some(git_dir) = resolved(&top.join(link.trim())) else {
        return false;
    };
    if !roots.contains(&git_dir) || !git_dir.is_dir() {
        return false;
    }
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => match resolved(&git_dir.join(text.trim())) {
            Some(common) if roots.contains(&common) => common,
            _ => return false,
        },
        Err(_) => git_dir.clone(),
    };
    if common != git_dir {
        if git_dir.parent() != Some(common.join("worktrees").as_path()) {
            return false;
        }
        let Ok(back) = std::fs::read_to_string(git_dir.join("gitdir")) else {
            return false;
        };
        let Some(back) = resolved(Path::new(back.trim())) else {
            return false;
        };
        if back != dot {
            return false;
        }
    }
    !config_unsafe(&git_dir) && !config_unsafe(&common)
}

/// Whether `git_dir`, and the common dir it names through `commondir` when it names another, lies
/// inside `roots` and neither config is unsafe.
fn git_dirs_ok(git_dir: &Path, roots: &Roots) -> bool {
    if config_unsafe(git_dir) {
        return false;
    }
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => match resolved(&git_dir.join(text.trim())) {
            Some(common) if roots.contains(&common) => !config_unsafe(&common),
            _ => false,
        },
        Err(_) => true,
    }
}

/// Whether a repository config could move its work tree outside the checkout or include another
/// config: an uncertainty that turns the allowance off. A repo made by `git init` or `git clone`
/// in scratch has neither.
fn config_unsafe(git_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(git_dir.join("config")) else {
        return git_dir.join("config").exists();
    };
    text.lines().any(|line| {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        let key = lower
            .split(|c: char| c == '=' || c.is_whitespace())
            .next()
            .unwrap_or_default();
        key == "worktree" || lower.starts_with("[include")
    })
}

/// Whether `path` holds nothing at all, not even a link to nothing.
fn is_absent(path: &Path) -> bool {
    matches!(
        path.symlink_metadata(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Whether `git init` or `git worktree add` may take `path`: nothing is there, or it is a real
/// folder with no entries (a link is never a folder here, even one to an empty folder).
fn is_free_for_init(path: &Path) -> bool {
    is_absent(path)
        || (path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && path
                .read_dir()
                .is_ok_and(|mut entries| entries.next().is_none()))
}

/// Whether `git init` may target `path`: inside `roots`, absent, or a real folder that either has
/// no `.git` entry or is already a repository wholly inside `roots`.
fn init_target_ok(path: &Path, roots: &Roots) -> bool {
    if !roots.contains(path) {
        return false;
    }
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Ok(meta) if meta.is_dir() => {
            dot_git(path).symlink_metadata().is_err() || repository_in_roots(path, roots)
        }
        _ => false,
    }
}

/// Whether `command` holds a shell scope boundary outside quotes: a subshell or command
/// substitution, a pipeline, or a background `&`. A `cd` inside one does not move the shell the
/// later segments run in, and a folder one line made inside one is not there afterwards, so when
/// one is present the git allowance keeps no directory or noted folder from earlier segments.
pub(super) fn has_scope_boundary(command: &str) -> bool {
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' => {
                for ch in chars.by_ref() {
                    if ch == '\'' {
                        break;
                    }
                }
            }
            '"' => {
                while let Some(ch) = chars.next() {
                    match ch {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        '`' => return true,
                        '$' if chars.peek() == Some(&'(') => return true,
                        _ => {}
                    }
                }
            }
            '(' | ')' | '{' | '}' | '`' => return true,
            '$' if chars.peek() == Some(&'{') => {
                chars.next();
                let mut body = String::new();
                for ch in chars.by_ref() {
                    if ch == '}' {
                        break;
                    }
                    body.push(ch);
                }
                // A substitution nested in the braces is a scope boundary like any other.
                if body.contains("$(") || body.contains('`') {
                    return true;
                }
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                } else {
                    return true;
                }
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                } else if chars.peek() != Some(&'>') {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `name` is a plain branch name for `git init -b`: non-empty, no leading dash or slash,
/// and no ref character git rejects or that could name another path.
fn branch_name_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '/'])
        && !name.contains("..")
        && !name.contains(['~', '^', ':', '?', '*', '[', '\\', ' ', '\t'])
}

/// The target folder of a `git init` whose arguments stay inside `roots` and whose target is free,
/// or `None` when the command is not allowed. No target means the starting directory `dir`.
fn init_target(args: &[Word], dir: &Path, roots: &Roots) -> Option<PathBuf> {
    let mut target: Option<&str> = None;
    let mut at = 0;
    while at < args.len() {
        let word = &args[at];
        if word.opaque {
            return None;
        }
        let text = word.text.as_str();
        if text == "-b" || text == "--initial-branch" {
            let value = plain_arg(args, at + 1)?;
            if !branch_name_ok(value) {
                return None;
            }
            at += 2;
            continue;
        }
        if let Some(value) = text.strip_prefix("--initial-branch=") {
            if !branch_name_ok(value) {
                return None;
            }
            at += 1;
            continue;
        }
        if text.starts_with('-') {
            if !INIT_OPTIONS.contains(&text) {
                return None;
            }
        } else if target.replace(text).is_some() {
            return None;
        }
        at += 1;
    }
    let target = target
        .and_then(|word| resolve_word(dir, word))
        .or_else(|| resolved(dir))?;
    if init_target_ok(&target, roots) {
        Some(target)
    } else {
        None
    }
}

/// The destination folder of a `git clone` whose arguments name one source and one absent
/// destination inside `roots`, with only the options in [`CLONE_FLAGS`] and
/// [`CLONE_VALUE_OPTIONS`]; or `None` when the command is not allowed.
fn clone_target(args: &[Word], dir: &Path, roots: &Roots) -> Option<PathBuf> {
    let mut positional: Vec<&Word> = Vec::new();
    let mut at = 0;
    while at < args.len() {
        let word = &args[at];
        if word.opaque {
            return None;
        }
        let text = word.text.as_str();
        if !text.starts_with('-') {
            positional.push(word);
            at += 1;
        } else if CLONE_FLAGS.contains(&text) {
            at += 1;
        } else if CLONE_VALUE_OPTIONS.contains(&text) {
            let Some(value) = args.get(at + 1) else {
                return None;
            };
            if value.opaque || value.text.is_empty() || value.text.starts_with('-') {
                return None;
            }
            at += 2;
        } else if ["--branch=", "--depth=", "--origin="]
            .iter()
            .any(|prefix| text.strip_prefix(prefix).is_some_and(|value| !value.is_empty()))
        {
            at += 1;
        } else {
            return None;
        }
    }
    let [source, destination] = positional.as_slice() else {
        return None;
    };
    let _ = source;
    let target = resolve_word(dir, &destination.text)?;
    (roots.contains(&target) && is_free_for_init(&target)).then_some(target)
}

/// The path a `git worktree add` or `move` creates, when it is inside `roots` and free.
fn worktree_new_path(args: &[Word], dir: &Path, roots: &Roots) -> Option<PathBuf> {
    match plain_arg(args, 0)? {
        "add" => {
            let path = args[1..]
                .iter()
                .filter(|word| !word.opaque && !word.text.starts_with('-'))
                .map(|word| word.text.as_str())
                .find(|text| resolve_word(dir, text).is_some_and(|p| roots.contains(&p)))?;
            let target = resolve_word(dir, path)?;
            (roots.contains(&target) && is_free_for_init(&target)).then_some(target)
        }
        _ => None,
    }
}

/// Whether a `git worktree` subcommand stays inside `roots`: `add` and `move` take a new path
/// inside that must be free, `remove` a path inside, and the remaining subcommands only touch the
/// (already inside) repository's admin dirs.
fn worktree_allowed(
    args: &[Word],
    dir: &Path,
    git_dir: &Option<PathBuf>,
    work_tree: &Option<PathBuf>,
    roots: &Roots,
    line: &Line,
) -> bool {
    let Some(sub) = plain_arg(args, 0) else {
        return false;
    };
    let rest = &args[1..];
    if !matches!(sub, "add" | "move" | "remove") {
        return matches!(sub, "list" | "prune" | "repair" | "lock" | "unlock");
    }
    if !repo_ok(dir, git_dir, work_tree, roots, line) {
        return false;
    }
    let mut positional: Vec<&str> = Vec::new();
    let mut at = 0;
    while at < rest.len() {
        let word = &rest[at];
        if word.opaque {
            return false;
        }
        let text = word.text.as_str();
        if sub == "add" && text.starts_with('-') {
            match text {
                "-f" | "--force" | "--detach" | "--checkout" | "--no-checkout" | "--lock"
                | "--quiet" | "-q" | "--guess-remote" | "--track" | "--no-track" | "--orphan" => {
                    at += 1;
                }
                "-b" | "-B" | "--reason" => {
                    let Some(value) = plain_arg(rest, at + 1) else {
                        return false;
                    };
                    if value.is_empty() {
                        return false;
                    }
                    at += 2;
                }
                _ => return false,
            }
        } else if text.starts_with('-') {
            return false;
        } else {
            positional.push(text);
            at += 1;
        }
    }
    match sub {
        "add" => {
            let Some(path) = positional.first() else {
                return false;
            };
            let Some(target) = resolve_word(dir, path) else {
                return false;
            };
            roots.contains(&target) && is_free_for_init(&target)
        }
        "move" => {
            let [old, new] = positional.as_slice() else {
                return false;
            };
            let (Some(old), Some(new)) = (resolve_word(dir, old), resolve_word(dir, new)) else {
                return false;
            };
            roots.contains(&old) && roots.contains(&new) && old.is_dir() && is_absent(&new)
        }
        "remove" => {
            let Some(path) = positional.first() else {
                return false;
            };
            resolve_word(dir, path).is_some_and(|old| roots.contains(&old))
        }
        _ => true,
    }
}

/// Whether a `git config` stays inside `roots`: `--file`/`-f` must name a file inside, `--global`
/// and `--system` are refused (their target is outside the scratch roots), and a local config needs
/// the repository inside.
fn config_allowed(
    args: &[Word],
    dir: &Path,
    git_dir: &Option<PathBuf>,
    work_tree: &Option<PathBuf>,
    roots: &Roots,
    line: &Line,
) -> bool {
    let mut file_target = false;
    let mut at = 0;
    while at < args.len() {
        let word = &args[at];
        if word.opaque {
            return false;
        }
        let text = word.text.as_str();
        if text == "--global" || text == "--system" {
            return false;
        }
        if text.starts_with("--") {
            let name = text.split('=').next().unwrap_or(text);
            if name.len() > 2
                && ["--file", "--global", "--system"]
                    .iter()
                    .any(|option| option.starts_with(name) && *option != name)
            {
                return false;
            }
        }
        if text == "--file" || text == "-f" {
            let Some(value) = plain_arg(args, at + 1) else {
                return false;
            };
            let Some(path) = resolve_word(dir, value) else {
                return false;
            };
            if !roots.contains(&path) {
                return false;
            }
            file_target = true;
            at += 2;
            continue;
        }
        if let Some(value) = text.strip_prefix("--file=") {
            let Some(path) = resolve_word(dir, value) else {
                return false;
            };
            if !roots.contains(&path) {
                return false;
            }
            file_target = true;
        }
        at += 1;
    }
    file_target || repo_ok(dir, git_dir, work_tree, roots, line)
}

/// Whether `git bundle create <file>` writes its file inside `roots`.
fn bundle_allowed(args: &[Word], dir: &Path, roots: &Roots) -> bool {
    let Some(sub) = plain_arg(args, 0) else {
        return false;
    };
    if sub != "create" {
        return false;
    }
    let mut file: Option<&str> = None;
    for word in &args[1..] {
        let text = word.text.as_str();
        if text.starts_with('-') {
            if !matches!(text, "-q" | "--quiet" | "--progress" | "--all" | "--branches" | "--tags") {
                return false;
            }
            continue;
        }
        if file.is_none() {
            file = Some(text);
        }
    }
    let Some(file) = file else {
        return false;
    };
    resolve_word(dir, file).is_some_and(|path| roots.contains(&path))
}

/// Whether every option of `args` that names an output path stays inside `roots`, and no option
/// that runs another program or lets a patch escape the work tree is present.
fn args_paths_allowed(args: &[Word], dir: &Path, roots: &Roots) -> bool {
    const VALUE_OPTIONS: &[&str] = &[
        "--output",
        "--output-directory",
        "--directory",
        "--separate-git-dir",
    ];
    let inside = |word: &str| resolve_word(dir, word).is_some_and(|path| roots.contains(&path));
    let mut at = 0;
    while at < args.len() {
        let word = &args[at];
        let text = word.text.as_str();
        if text.starts_with('-') {
            if word.opaque {
                return false;
            }
            if text.starts_with("--") {
                let name = text.split('=').next().unwrap_or(text);
                let guarded = VALUE_OPTIONS
                    .iter()
                    .chain(["--file", "--work-tree", "--git-dir"].iter());
                let is_full = VALUE_OPTIONS.contains(&name)
                    || matches!(name, "--file" | "--work-tree" | "--git-dir");
                if name.len() > 2 && !is_full && guarded.clone().any(|option| option.starts_with(name)) {
                    return false;
                }
            }
            if text.starts_with("--upload-pack")
                || text.starts_with("--receive-pack")
                || text.starts_with("--exec")
                || text == "--unsafe-paths"
                || text == "-O"
            {
                return false;
            }
            if VALUE_OPTIONS.contains(&text) || text == "-o" {
                let Some(value) = plain_arg(args, at + 1) else {
                    return false;
                };
                if !inside(value) {
                    return false;
                }
                at += 2;
                continue;
            }
            if let Some(value) = VALUE_OPTIONS
                .iter()
                .find_map(|option| text.strip_prefix(option).and_then(|rest| rest.strip_prefix('=')))
            {
                if !inside(value) {
                    return false;
                }
            } else if text.starts_with("-o") && text.len() > 2 {
                if !inside(&text[2..]) {
                    return false;
                }
            }
        }
        at += 1;
    }
    true
}
