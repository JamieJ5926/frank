//! The safety gate in front of every tool call.
//!
//! It applies the deny rules, the ask rules, the delete-scope rules and the program-word rule for a literal.
//! The policy is TOML: the shipped defaults in `assets/config/deny-defaults.toml` are compiled in with
//! `include_str!`, and the user's deny file is layered on top. Hooks run through the `CallHooks` seam.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::approvals::{Ticket, TicketSource, TicketStatus, TicketStore};
use crate::hooks::{AfterVerdict, CallHooks, HookVerdict};
use crate::pending_approval::{self, Verdict};
use crate::secrets::Secrets;
use frank_tool_trait::types::{AgentToolResult, BoxFuture};
use frank_types::{ApprovalMode, ApprovalPolicy, ToolCall};

mod login_home;
mod parse;
mod policy;
mod project;
mod quoted_redirect;
mod temp_output;
use policy::{Refuse, is_long_prefix_word};

use parse::{End, Expansion, MASKED, Parsed, Simple, UNKNOWN, parse_commands, runs_text, unknown};

/// The shipped deny and ask patterns, loaded before the user's deny file.
const BUILT_IN_DEFAULTS: &str = include_str!("../../../assets/config/deny-defaults.toml");

/// Gate decision for one tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum GateDecision {
    /// Proceed with the args the model asked for.
    Allow { args: Value },
    /// Refuse with a human-readable reason.
    Deny { reason: String },
    /// Hold for approval with the args under review plus a reason.
    Ask { args: Value, reason: String },
}

/// The deny and ask patterns, compiled, and the roots a recursive force delete may run inside. A
/// call whose command matches a pattern is refused or held.
#[derive(Debug, Clone)]
pub struct DenyPolicy {
    /// The built-in deny patterns, bash rules only.
    deny: Vec<Pattern>,
    /// The deny patterns the user's deny file adds. They apply to every tool, a write or edit path included.
    user_deny: Vec<Pattern>,
    ask: Vec<Pattern>,
    /// Programs that run another program named in their arguments, such as `sudo` or `env`.
    wrappers: Vec<String>,
    /// Path prefixes that name a device, not a file: a write to one is no write.
    device_paths: Vec<String>,
    delete_roots: Vec<DeleteRoot>,
    /// The `protectedPaths` entries, each `~`, `~/x` or absolute. See [`Guarded`].
    protected_paths: Vec<String>,
    delete_unparsed: Vec<Pattern>,
    /// The agent directory `{agentDir}/<path>` roots resolve under. Set by [`DenyPolicy::with_agent_dir`].
    agent_dir: Option<PathBuf>,
    /// The lane's own folder, set by [`DenyPolicy::with_lane_folder`].
    lane_folder: Option<PathBuf>,
    /// The configured lanes folder the `{lanesDir}` root resolves to, set by [`DenyPolicy::with_lanes_dir`].
    lanes_dir: Option<PathBuf>,
    /// `REGEX => REPLACEMENT` rules for `bash` only: a matching command is refused with the
    /// replacement as the reason.
    refuse: Vec<Refuse>,
    /// The tools the session offers, set by [`DenyPolicy::offering`]. A refuse rule with a `when TOOL:`
    /// scope applies only when its tool is in here.
    offered_tools: BTreeSet<String>,
    /// Whether this seat may write at all. Set only by [`DenyPolicy::read_only_seat`].
    seat_writes: SeatWrites,
    /// The `publishes` and `usesNetwork` entries the `project` mode reads: the shipped ones, then the user's.
    publishes: Vec<Pattern>,
    uses_network: Vec<Pattern>,
    /// The host names, beside the loopback IP addresses, that a `curl` or `wget` may name and still run with no question.
    /// Read from the built-in defaults' `loopbackHosts` only. See `loopback_url` in `project.rs`.
    loopback_hosts: Vec<String>,
    /// The user's own `protectedPaths` entries, kept apart from the shipped ones. See [`DenyPolicy::user_protected`].
    user_protected_entries: Vec<String>,
    /// The deny file the user's entries came from, named in a refusal. Set by [`DenyPolicy::load`].
    deny_file: Option<PathBuf>,
}

/// What a seat's shell writes may do: anything (an ordinary seat) or nothing (a read-only seat).
/// See [`DenyPolicy::read_only_seat`].
#[derive(Debug, Clone, PartialEq)]
pub enum SeatWrites {
    /// No restriction: the seat offers an edit or a write tool.
    Any,
    /// Nothing: a lane with no edit and no write tool writes nothing.
    None,
}

/// What a call does to one place it names: writes it, or removes or moves it. A removal or move also reaches a
/// folder above a protected path, not only a path inside one.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reach {
    Write,
    Remove,
}

/// One place a call writes, removes or moves, with its links followed.
#[derive(Debug, Clone)]
struct Target {
    path: PathBuf,
    reach: Reach,
}

/// One root a recursive force delete may delete inside, as the deny file writes it.
#[derive(Debug, Clone)]
enum DeleteRoot {
    /// The session working directory. One that is a home directory or a folder above one is not a
    /// project root: it grants no delete of what is directly in it or in a home (see
    /// [`Scan::may_delete_in`]).
    Cwd,
    /// The temp directory the process would use.
    TempDir,
    /// An environment variable's value. A root for a variable that is not set is skipped.
    Env(String),
    /// A path under the agent directory. A root is skipped when the policy has no agent directory.
    AgentDir(PathBuf),
    /// The lane's own folder, skipped when the policy has none.
    LaneFolder,
    /// The configured lanes folder (`lanes.workspaceDir`, or `{agentDir}/lanes` when empty), skipped when the
    /// policy has none. [`Scan::lanes_verdict`] can allow a lane folder in it; it never removes what the other roots allow.
    LanesDir,
    /// A path as written. A relative one is resolved against the working directory.
    Path(PathBuf),
}

/// A pattern compiled to a regex. A literal becomes the regex of its words, each escaped and
/// joined by `\s*`, so the spacing of the command text cannot slip past it. A regex is used as
/// written. Both match the command text after whitespace is collapsed. The regex compiles on the
/// first match, so a pattern no command reaches is never compiled.
#[derive(Debug, Clone)]
struct Pattern {
    source: String,
    /// The regex text: the escaped words of a literal, else `source`.
    text: String,
    re: OnceLock<Option<Arc<Regex>>>,
    words: Option<Vec<String>>,
}

impl Pattern {
    /// The compiled regex, or `None` when it cannot compile at match time (the size limit). The outcome
    /// is kept on the pattern, so a failing pattern is compiled once, not on every match.
    fn regex(&self) -> Option<&Regex> {
        self.re
            .get_or_init(|| shared_regex(&self.text).ok())
            .as_deref()
    }

    /// Whether the pattern matches `text`. A pattern that cannot compile matches everything, so the
    /// command is refused rather than run unchecked.
    fn is_match(&self, text: &str) -> bool {
        self.regex().is_none_or(|re| re.is_match(text))
    }
}

/// The places no recursive force delete may take, whatever the roots say: the home directories and the
/// protected paths, each with its final link followed and unfollowed. Two homes are guarded: the
/// process's own HOME, never the call's `env`, and the login account's ([`login_home::login_home`])
/// when it differs. A `~` protected path is guarded under both.
struct Guarded {
    home: Vec<PathBuf>,
    paths: Vec<PathBuf>,
}

impl Guarded {
    fn on_disk(protected: &[String]) -> Self {
        let mut homes: Vec<PathBuf> = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .into_iter()
            .collect();
        let login = login_home::login_home().filter(|login| !homes.contains(login));
        homes.extend(login);
        let mut guarded = Self {
            home: Vec::new(),
            paths: Vec::new(),
        };
        for home in &homes {
            push_forms(&mut guarded.home, home);
        }
        for entry in protected {
            match entry.strip_prefix('~') {
                Some(rest) => {
                    for home in &homes {
                        push_forms(&mut guarded.paths, &home.join(rest.trim_start_matches('/')));
                    }
                }
                None => push_forms(&mut guarded.paths, Path::new(entry)),
            }
        }
        guarded
    }

    /// Whether deleting `path` takes a home directory or a folder above it, or a protected path, a folder
    /// above one or anything inside one.
    fn refuses(&self, path: &Path) -> bool {
        self.home.iter().any(|home| within(home, path))
            || self
                .paths
                .iter()
                .any(|kept| within(kept, path) || within(path, kept))
    }
}

/// Adds the two places `path` names: its final link unfollowed, which `rm` removes, and followed.
fn push_forms(forms: &mut Vec<PathBuf>, path: &Path) {
    let path = normalize(path);
    forms.extend(physical_target(&path.to_string_lossy(), &path));
    forms.extend(physical(&path));
}

/// Whether `path` is `base` or lies inside it. macOS matches names without regard to case, and a link
/// keeps the spelling it was written with (see [`spelled_on_disk`]), so case is ignored there.
fn within(path: &Path, base: &Path) -> bool {
    let same =
        |a: &OsStr, b: &OsStr| a == b || cfg!(target_os = "macos") && a.eq_ignore_ascii_case(b);
    let mut parts = path.components();
    base.components().all(|wanted| {
        parts
            .next()
            .is_some_and(|part| same(part.as_os_str(), wanted.as_os_str()))
    })
}

/// The refusal for a recursive force delete that [`Guarded::refuses`].
fn guarded_refusal(target: &str) -> String {
    format!(
        "blocked by deny policy: recursive force delete of {target}: it names the home directory or a protected folder"
    )
}

/// The refusal for the first recursive force delete in `simples` that names a path outside `roots`
/// or a [`Guarded`] place, else `None`. `here` is the directory the first command runs in. A command substitution runs in a
/// subshell before the command that holds it, in the directory that command starts in, and a `cd`
/// inside it does not move the directory of the commands after it. `linked` is set once a command
/// makes a link or a directory (`ln`, `mv`, `mkdir`), which the disk does not show yet to the
/// commands after it, so a delete after that is unreadable.
fn scan_deletes(
    simples: &[Simple],
    mut here: Option<Dir>,
    ctx: &Scan<'_>,
    linked: &mut Vec<Made>,
    blanket: Option<&str>,
) -> Option<String> {
    // `moved` marks a directory that a `cd` set only when its `&&` succeeded. The chain may end
    // with that `cd` never run, so the directory is then unknown.
    let mut moved = false;
    let mut prev_end = End::Seq;
    // The `for` loop whose body is being read: its variable, and the directories its glob list
    // resolves in. `None` once a body command may set the variable, or after `done`.
    let mut for_loop: Option<(String, Vec<PathBuf>)> = None;
    for simple in simples {
        let words = simple.words.as_slice();
        for sub in &simple.subs {
            if let Some(refusal) = scan_deletes(sub, here.clone(), ctx, linked, blanket) {
                return Some(refusal);
            }
        }
        let chained = matches!(prev_end, End::Seq | End::And);
        prev_end = simple.end;
        if let Some((name, _)) = &for_loop {
            let mut set = BTreeSet::new();
            note_command_names(&mut set, words, &simple.expansions, ctx.wrappers);
            if simple.sets.contains(name) || set.contains(name) || set.contains(EVERY_NAME) {
                for_loop = None;
            }
        }
        let loop_var = for_loop.as_ref().map(|(name, _)| name.as_str());
        match rm_call(simple, ctx.wrappers, loop_var) {
            RmCall::NotRm => {}
            RmCall::Unreadable => {
                if let Some(refusal) = (ctx.unreadable)() {
                    return Some(refusal);
                }
            }
            RmCall::Expands(target) => {
                return Some(format!(
                    "blocked by deny policy: recursive force delete of {}: the shell expands it into names the gate cannot read; name the literal paths in a plain `rm` call of its own, with no `$` variable or glob",
                    shown(&target)
                ));
            }
            RmCall::Targets(targets) => {
                if let (Some(reason), Some(first)) = (blanket, targets.first()) {
                    return Some(format!(
                        "blocked by deny policy: recursive force delete of {}: {reason}",
                        shown(first)
                    ));
                }
                let made: &[Made] = if ctx.out_of_order {
                    ctx.made_all
                } else {
                    linked.as_slice()
                };
                let reason = if ctx.out_of_order {
                    LOOP_OR_PIPE
                } else {
                    LINKED_BEFORE
                };
                let here_dir = here.as_ref().map(|dir| dir.physical.as_path());
                for target in &targets {
                    if let Some(name) = loop_ref(target) {
                        // The variable of a `for` loop over globs: the loop checked its directories.
                        let dirs = match &for_loop {
                            Some((var, dirs)) if var == name => dirs,
                            _ => {
                                return Some(format!(
                                    "blocked by deny policy: recursive force delete of {}: the shell expands it into names the gate cannot read; name the literal paths in a plain `rm` call of its own, with no `$` variable or glob",
                                    shown(target)
                                ));
                            }
                        };
                        if dirs.iter().any(|dir| ctx.guarded().refuses(dir)) {
                            return Some(guarded_refusal(&shown(target)));
                        }
                        if dirs.iter().any(|dir| reaches(made, dir, dir, true)) {
                            return Some(format!(
                                "blocked by deny policy: recursive force delete of {}: {reason}",
                                shown(target)
                            ));
                        }
                        continue;
                    }
                    if target.split('/').any(|part| part == "..") && !made.is_empty() {
                        // `..` folds after the links before it, so a `..` in the text can walk through a link
                        // the command made, which the text folds away.
                        return Some(format!(
                            "blocked by deny policy: recursive force delete of {}: {reason}",
                            shown(target)
                        ));
                    }
                    let Some(joined) = resolve_target(target, here_dir, ctx.lookup) else {
                        return Some(format!(
                            "blocked by deny policy: recursive force delete of {target}: the directory it runs in cannot be read"
                        ));
                    };
                    let Some(path) = physical_target(target, &joined) else {
                        return Some(format!(
                            "blocked by deny policy: recursive force delete of {target}: its path loops through symbolic links"
                        ));
                    };
                    if ctx.guarded().refuses(&path) {
                        return Some(guarded_refusal(target));
                    }
                    if reaches(made, &path, &normalize(&joined), walks(target)) {
                        return Some(format!(
                            "blocked by deny policy: recursive force delete of {target}: {reason}"
                        ));
                    }
                    let allowed = ctx.lanes_verdict(&path) == Some(true)
                        || path.parent().is_some_and(|dir| {
                            ctx.may_delete_in(dir)
                                || (ctx.lane_roots.iter().any(|root| dir.starts_with(root))
                                    && ctx.session != Some(path.as_path()))
                        });
                    if !allowed {
                        return Some(delete_refusal(target, &path, ctx));
                    }
                }
            }
        }
        if let Some(dests) = makes(simple, ctx.wrappers) {
            let here_dir = here.as_ref().map(|dir| dir.physical.as_path());
            for dest in dests {
                linked.push(
                    match dest.and_then(|raw| resolve_target(&raw, here_dir, ctx.lookup)) {
                        Some(joined) => Made::At(normalize(&joined)),
                        None => Made::Anywhere,
                    },
                );
            }
        }
        if simple.expansions[0] != Expansion::Literal {
            // The program may be `cd` under another name, so the directory is unknown after it.
            here = None;
            moved = false;
        }
        if program_word(words).is_some_and(|name| ctx.movers.contains(name)) {
            // The function may have changed the directory.
            here = None;
            moved = false;
        }
        if words[0] == "for" {
            for_loop = for_loop_dirs(simple, here.as_ref().map(|dir| dir.physical.as_path()), ctx);
        }
        if words[0] == "done" {
            for_loop = None;
        }
        step_dir(
            simple,
            &mut here,
            &mut moved,
            chained,
            ctx.lookup,
            ctx.shell_opts,
        );
    }
    None
}

/// Moves `here` past one simple command, as the shell does. A `cd` or `pushd` sets it only when its `&&`
/// chain is trusted (`moved`), else makes it unknown. `popd`, `eval` and the other words that may change the
/// directory make it unknown. `done` never changes the directory, and any other command keeps it while a
/// trusted `&&` chain carries on.
fn step_dir(
    simple: &Simple,
    here: &mut Option<Dir>,
    moved: &mut bool,
    chained: bool,
    lookup: &dyn Fn(&str) -> Option<String>,
    shell_opts: bool,
) {
    match simple.words[0].as_str() {
        "done" => {}
        "cd" | "pushd" => {
            let trusted = chained && !simple.negated && !simple.assigned && simple.end == End::And;
            *here = if trusted {
                cd_target(simple, here.as_ref(), lookup)
                    .and_then(|target| cd_place(target, shell_opts))
            } else {
                None
            };
            *moved = trusted;
        }
        "popd" | "eval" | "source" | "." | "builtin" | "command" | "enable" | "shopt" => {
            *here = None;
            *moved = false;
        }
        _ => {
            if *moved && simple.end != End::And {
                *here = None;
                *moved = false;
            }
        }
    }
}

/// What a scan of one command reads for every delete in it: the roots, the fallback for an unreadable
/// delete, the wrappers, whether the order of the command is unreadable (a loop, a pipe or a `&`), every
/// place its commands make when it is, and whether a shell option may make `cd` physical.
struct Scan<'a> {
    roots: &'a [PathBuf],
    /// Lane roots grant no delete of the session directory itself.
    lane_roots: &'a [PathBuf],
    /// The lanes folder (`{lanesDir}`), judged by [`Scan::lanes_verdict`] in addition to the other roots.
    lanes_roots: &'a [PathBuf],
    /// The session directory on disk.
    session: Option<&'a Path>,
    lookup: &'a dyn Fn(&str) -> Option<String>,
    unreadable: &'a dyn Fn() -> Option<String>,
    wrappers: &'a [String],
    out_of_order: bool,
    made_all: &'a [Made],
    shell_opts: bool,
    /// See [`Parsed::movers`].
    movers: &'a BTreeSet<String>,
    protected: &'a [String],
    /// Read from disk on the first delete that needs it.
    guarded: OnceCell<Guarded>,
}

impl Scan<'_> {
    /// Whether `{lanesDir}` grants a delete of `path`: `Some(true)` for a lane folder the job may delete, `Some(false)`
    /// for a path inside the lanes folder it does not grant, and `None` when `path` is not inside it. A `Some(false)`
    /// does not refuse: the other roots still decide, as before this root existed, so it only ever adds an allowance.
    /// With a lane folder set (`lane_roots` is non-empty) only what is inside that own
    /// folder is allowed, not the folder itself and not another lane's. With none, only a `lane-<digits>` folder
    /// directly in the lanes folder, or what is inside one, and never the session directory or the lanes folder itself.
    fn lanes_verdict(&self, path: &Path) -> Option<bool> {
        let below = self
            .lanes_roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())?;
        if self.session == Some(path) {
            return Some(false);
        }
        Some(if self.lane_roots.is_empty() {
            match below.components().next() {
                Some(std::path::Component::Normal(name)) => name
                    .to_str()
                    .and_then(|name| name.strip_prefix("lane-"))
                    .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())),
                _ => false,
            }
        } else {
            path.parent().is_some_and(|dir| self.lane_roots.iter().any(|root| dir.starts_with(root)))
        })
    }

    fn guarded(&self) -> &Guarded {
        self.guarded
            .get_or_init(|| Guarded::on_disk(self.protected))
    }

    /// Whether some root lets a delete take what is directly in `dir`. The session directory, when it
    /// holds a home, does not for itself or for such a home.
    fn may_delete_in(&self, dir: &Path) -> bool {
        let is_dir = |other: &Path| within(dir, other) && within(other, dir);
        self.roots.iter().any(|root| {
            dir.starts_with(root)
                && !(self.session == Some(root.as_path())
                    && self
                        .guarded()
                        .home
                        .iter()
                        .any(|home| within(home, root) && (is_dir(root) || is_dir(home))))
        })
    }
}

/// The refusal reason when a link is made earlier in the command, read in its text order.
const LINKED_BEFORE: &str = "a link may be made earlier in this command";

/// The refusal reason when a link may be made in a loop or beside a pipe or `&`, where the order of the
/// commands is not the order of the text.
const LOOP_OR_PIPE: &str = "a link may be made in a loop or beside a pipe or &";

/// Where the shell is. `logical` is the directory bash keeps, which a relative `cd ..` folds from;
/// `physical` is the place the kernel reads for a relative path, which a delete resolves against.
#[derive(Clone)]
struct Dir {
    logical: PathBuf,
    physical: PathBuf,
}

impl Dir {
    fn at(place: PathBuf) -> Self {
        Self {
            logical: place.clone(),
            physical: place,
        }
    }
}

/// The places one call resolves against, each walked at most once and only when a rule asks. It lives
/// for that call alone, since a link can change between calls.
struct Places<'a> {
    args: &'a Value,
    cwd: &'a Path,
    session: OnceCell<Option<PathBuf>>,
    start: OnceCell<Option<Dir>>,
}

impl<'a> Places<'a> {
    fn new(args: &'a Value, cwd: &'a Path) -> Self {
        Self {
            args,
            cwd,
            session: OnceCell::new(),
            start: OnceCell::new(),
        }
    }

    /// The session directory on disk.
    fn session(&self) -> Option<&Path> {
        self.session.get_or_init(|| physical(self.cwd)).as_deref()
    }

    /// The directory a bash call's commands start in: its `cwd` argument, else the session directory.
    fn start(&self) -> Option<&Dir> {
        self.start
            .get_or_init(|| {
                match self.args.get("cwd").and_then(Value::as_str) {
                    Some(dir) => bash_cwd(dir, self.cwd),
                    None => self.session().map(Path::to_path_buf),
                }
                .map(Dir::at)
            })
            .as_ref()
    }
}

/// A place a link or a directory is made at, which the disk does not show yet to the commands after it.
/// `Anywhere` when the command cannot say where it writes.
#[derive(Clone)]
enum Made {
    Anywhere,
    At(PathBuf),
}

/// Whether a delete reaches a place a command made. `place` is where the delete lands on disk and `text`
/// the target folded as written. A made place is reached when the delete is strictly below it, or when it
/// walks into it (`walks`): the made directory itself is not reached, but `made/` is.
fn reaches(made: &[Made], place: &Path, text: &Path, walks: bool) -> bool {
    let below = |path: &Path, root: &Path| path.starts_with(root) && (path != root || walks);
    made.iter().any(|maker| match maker {
        Made::Anywhere => true,
        Made::At(at) => std::iter::once(at.clone())
            .chain(physical(at))
            .any(|form| below(place, &form) || below(text, &form)),
    })
}

/// Whether a delete target walks into what it names: a trailing `/`, or a final `.` or `..`, which the
/// kernel follows through a link. `rm` removes a link itself otherwise.
fn walks(target: &str) -> bool {
    target.ends_with('/') || matches!(target.rsplit('/').next(), Some("." | ".."))
}

/// The directories a `for NAME in GLOB...` loop's list resolves in, when the loop may be read. Every item
/// must be a glob whose directory part is literal and lies inside a root or is one (or lies strictly inside a
/// lane root without holding the session directory directly, so neither the lane folder nor the session
/// directory can be a match), and whose last part does not start with `.` (so `..` is never matched). A brace
/// list in either part is refused: the shell expands it before the glob, so the text does not say what the
/// glob matches. NAME must be an ordinary variable. `None` otherwise.
fn for_loop_dirs(
    simple: &Simple,
    here: Option<&Path>,
    ctx: &Scan<'_>,
) -> Option<(String, Vec<PathBuf>)> {
    let [_, name, keyword, items @ ..] = simple.words.as_slice() else {
        return None;
    };
    if keyword.as_str() != "in" || items.is_empty() || !is_plain_name(name) || special(name) {
        return None;
    }
    let mut dirs = Vec::with_capacity(items.len());
    for (item, expansion) in items.iter().zip(&simple.expansions[3..]) {
        if *expansion != Expansion::Glob || unknown(item) {
            return None;
        }
        let (dir, last) = match item.rsplit_once('/') {
            Some(("", last)) => ("/", last),
            Some((dir, last)) => (dir, last),
            None => (".", item.as_str()),
        };
        if dir.contains(['*', '?', '[', '{']) || last.contains('{') || last.starts_with('.') {
            return None;
        }
        let place = physical(&resolve_target(dir, here, ctx.lookup)?)?;
        // A glob directory may be a root itself (`/tmp/hv-i*` with `/tmp` a root): its matches are
        // children of the root, never the root itself, since the last part does not start with `.`.
        // A lane root is wider (it holds the session worktree `wt`), so only directories below it
        // qualify, and none whose direct children include the session directory.
        let in_root = ctx.roots.iter().any(|root| place.starts_with(root))
            || ctx.lane_roots.iter().any(|root| {
                place.starts_with(root)
                    && place.as_path() != root.as_path()
                    && !ctx
                        .session
                        .is_some_and(|session| session.parent() == Some(place.as_path()))
            });
        if !in_root {
            return None;
        }
        dirs.push(place);
    }
    Some((name.clone(), dirs))
}

/// The text before each pipe in `raw` that feeds a python which reads its program from stdin, for a
/// command the scanner cannot read. Such a command has no producer words, so the text before the pipe is
/// taken as the program. Every such pipe counts. Each pipe's following words, past any leading `&` and
/// whitespace (newlines included), stop at `;`, `&`, `|` or a newline.
fn unparsed_producers<'a>(raw: &'a str, wrappers: &[String]) -> Vec<&'a str> {
    raw.match_indices('|')
        .filter_map(|(at, _)| {
            let after = raw[at + 1..].trim_start_matches(|c: char| c == '&' || c.is_whitespace());
            let segment = after
                .split(['\n', ';', '&', '|'])
                .next()
                .unwrap_or_default();
            let words: Vec<String> = segment.split_whitespace().map(str::to_owned).collect();
            python_starts(&words, wrappers)
                .into_iter()
                .any(|start| reads_pipe_program(&words[start + 1..], None))
                .then_some(&raw[..at])
        })
        .collect()
}

/// Whether a python with these arguments reads its program from its stdin: no `-c` or `-m` program
/// (attached or not) and no script operand that names the pipe. `-W`, `-X` and
/// `--check-hash-based-pycs` take their value as the next word, which is not a script name. After
/// `--` the next operand decides, as it does for any other operand. `here` is the directory the python runs
/// in, when it is known (see [`names_stdin`]).
fn reads_pipe_program(args: &[String], here: Option<&Path>) -> bool {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        if arg.starts_with("-c") || arg.starts_with("-m") {
            return false;
        }
        match arg.as_str() {
            "--" => {
                return args
                    .get(at + 1)
                    .is_none_or(|operand| names_stdin(operand, here));
            }
            "-W" | "-X" | "--check-hash-based-pycs" => at += 2,
            _ if arg.starts_with('-') && arg != "-" => at += 1,
            _ => return names_stdin(arg, here),
        }
    }
    true
}

/// The (destination, source) of each `ln` among these simple commands, as written: `ln -sf /dev/stdin s` gives
/// (`s`, `/dev/stdin`). The link is not on disk yet when the python runs, so a python that reads a destination
/// reads its source (see [`linked_source`]).
fn link_pairs(simples: &[&Simple], wrappers: &[String]) -> Vec<(String, String)> {
    simples
        .iter()
        .filter_map(|simple| {
            let program = program_index(&simple.words)?;
            let at = if basename(&simple.words[program]) == "ln" {
                program
            } else if wrappers
                .iter()
                .any(|wrapper| wrapper == basename(&simple.words[program]))
            {
                program
                    + 1
                    + simple.words[program + 1..]
                        .iter()
                        .position(|word| basename(word) == "ln")?
            } else {
                return None;
            };
            let args = &simple.words[at + 1..];
            // A `-t` among combined short flags (`-st`) names the directory, not the link: no pair.
            if args.iter().any(|word| {
                is_long_prefix_word(word, "--target-directory")
                    || (word.starts_with('-') && !word.starts_with("--") && word.contains('t'))
            }) {
                return None;
            }
            // `find -exec` ends its command with a `;` or `+` word, which is not an operand (see `makes`).
            let operands: Vec<&String> = args
                .iter()
                .filter(|word| !word.starts_with('-') && !matches!(word.as_str(), ";" | "+"))
                .collect();
            match operands.as_slice() {
                [source, dest] => Some(((*dest).clone(), (*source).clone())),
                // `ln -s TARGET` makes the link `basename(TARGET)` in the directory the shell is in, see `makes`.
                [source] => Some((basename(source).to_owned(), (*source).clone())),
                _ => None,
            }
        })
        .collect()
}

/// The source that an operand names through a link `dest` -> `source` the command makes, or `None`. The operand
/// names the link itself, a path under it (`dev2/stdin` under `dev2`), or, when both are relative, a relative
/// operand that is the tail of the destination (`p` for `ra/p`: the directory `ra` is not known before the
/// command runs). The test is on the text only; the link is never read from disk.
fn linked_source(operand: &str, dest: &str, source: &str) -> Option<String> {
    // A destination the command text cannot spell (`ln -s /dev/stdin "$d"`) may be any relative name.
    if dest.contains(UNKNOWN) {
        return (!operand.starts_with('/')).then(|| source.to_owned());
    }
    if operand.starts_with('/') != dest.starts_with('/') {
        return None;
    }
    let operand_parts = folded(operand).join("/");
    let dest_parts = folded(dest).join("/");
    if operand_parts == dest_parts {
        Some(source.to_owned())
    } else if let Some(rest) = operand_parts.strip_prefix(&format!("{dest_parts}/")) {
        Some(format!("{source}/{rest}"))
    } else if !operand.starts_with('/') && dest_parts.ends_with(&format!("/{operand_parts}")) {
        Some(source.to_owned())
    } else {
        None
    }
}

/// The operand words of a python with each word replaced by the source it names through a link (see
/// [`linked_source`]). A word that names no link is kept.
fn linked_words(words: &[String], links: &[(String, String)]) -> Vec<String> {
    words
        .iter()
        .map(|word| {
            // The link the operand is spelled as wins over a link it is only inside or a tail of; among
            // links with the same name the last one made is in place (`ln -sf` replaces it).
            links
                .iter()
                .rev()
                .find_map(|(dest, source)| {
                    (word.starts_with('/') == dest.starts_with('/') && folded(word) == folded(dest))
                        .then(|| source.clone())
                })
                .or_else(|| {
                    links
                        .iter()
                        .find_map(|(dest, source)| linked_source(word, dest, source))
                })
                .unwrap_or_else(|| word.clone())
        })
        .collect()
}

/// The characters that make an operand something other than one plain name: process substitution (`<` `>`
/// `(` `)`), expansion (`$`, backtick), quoting (`"`, `'`, `\`) and globbing (`*` `?` `[` `]` `{` `}`). The
/// reader cannot read such an operand as one fixed name, so it may expand to the pipe and is taken as one.
const UNPLAIN_NAME_CHARS: &[char] = &[
    '<', '>', '(', ')', '$', '`', '"', '\'', '\\', '*', '?', '[', ']', '{', '}',
];

/// The parts of a path once empty parts, `.` and `..` are folded.
fn folded(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts
}

/// Whether a script operand names the pipe: `-`, or a path that, once folded, is `dev/stdin` or the fd 0 of
/// `dev/fd`, `proc/self/fd` or `proc/thread-self/fd` (`/dev/fd/00` counts). `here` is the directory the
/// python runs in: a relative operand is read from it, and the kernel alias `/proc/self/cwd` (or
/// `/proc/thread-self/cwd`) is that directory. With `here` unknown (a `cd` may not have run, or the start is a
/// remote cwd) the tail decides, so a path that only ends in those names is refused too. A path the disk
/// resolves differently from its text (a link on the way, such as `dev` linked to `/dev`) is judged by its
/// trailing names, so a link cannot hide the device, and by what its links lead to (see
/// [`links_to_pipe`]), so a link of any name to `/dev/stdin` names the pipe too.
fn names_stdin(operand: &str, here: Option<&Path>) -> bool {
    if operand == "-" || operand.contains(UNKNOWN) || operand.contains(UNPLAIN_NAME_CHARS) {
        return true;
    }
    let Some(dir) = here else {
        return pipe_tail(&folded(operand)).is_some();
    };
    let dir = dir.display().to_string();
    let joined = if operand.starts_with('/') {
        operand.to_owned()
    } else {
        format!("{dir}/{operand}")
    };
    let text = joined
        .replace("/proc/self/cwd", &dir)
        .replace("/proc/thread-self/cwd", &dir);
    let parts = folded(&text);
    let exact = physical(Path::new(&text)).is_some_and(|real| {
        let real = real.to_string_lossy();
        folded(&real) == parts
    });
    pipe_tail(&parts).is_some_and(|len| !exact || len == parts.len())
        || (!exact && links_to_pipe(Path::new(&text)))
}

/// How many trailing parts of a folded path name the pipe, or `None` when its tail does not.
fn pipe_tail(parts: &[&str]) -> Option<usize> {
    let (len, fd) = match parts {
        [.., "dev", "stdin"] => return Some(2),
        [.., "dev", "fd", fd] => (3, fd),
        [.., "proc", "self", "fd", fd] | [.., "proc", "thread-self", "fd", fd] => (4, fd),
        _ => return None,
    };
    (fd.parse::<u32>() == Ok(0)).then_some(len)
}

/// Whether the symlinks on disk lead `path` to the pipe. Every hop of the chain is read, because on
/// Linux `/dev/stdin` leads on to `/proc/self/fd/0` and then `pipe:[n]`, and so is the place the whole
/// path resolves to. A path whose name is fd 0 also has the chain of its folder read, so a folder linked
/// to `/dev/fd` names the pipe although Linux resolves it on to `/proc/<pid>/fd`.
fn links_to_pipe(path: &Path) -> bool {
    let named = |path: &Path| pipe_tail(&folded(&path.to_string_lossy())).is_some();
    // Whether a hop of the link chain from `start`, with `below` under it, names the pipe.
    let chain_named = |start: &Path, below: &OsStr| {
        let mut hop = start.to_path_buf();
        for _ in 0..MAX_SYMLINK_EXPANSIONS {
            let Ok(target) = std::fs::read_link(&hop) else {
                break;
            };
            // `join` keeps an absolute target as it is.
            hop = match hop.parent() {
                Some(parent) => parent.join(target),
                None => target,
            };
            if named(&hop.join(below)) {
                return true;
            }
        }
        false
    };
    let fd_zero = path
        .file_name()
        .filter(|name| name.to_str().and_then(|name| name.parse::<u32>().ok()) == Some(0));
    chain_named(path, OsStr::new(""))
        || fd_zero
            .zip(path.parent())
            .is_some_and(|(name, folder)| chain_named(folder, name))
        || physical(path).is_some_and(|real| named(&real))
}

/// Whether a word is a python interpreter name: `python`, or any `python3` name (`python3.13`, `python3.13t`,
/// `python3-dbg`) except `python3-config`, which is a config script that never runs its piped input.
fn is_python_word(word: &str) -> bool {
    let program = basename(word);
    program == "python" || (program.starts_with("python3") && !program.ends_with("-config"))
}

/// The words that may name the python a simple command runs: its first word when that is python, else,
/// behind a wrapper such as `env`, every python-named word after it. An option's value can carry a python
/// name (`env -u python3 python3`), so each candidate is tried and one that runs the pipe counts.
fn python_starts(words: &[String], wrappers: &[String]) -> Vec<usize> {
    let Some(first) = words.iter().position(|word| !is_assignment(word)) else {
        return Vec::new();
    };
    if wrappers
        .iter()
        .any(|wrapper| wrapper == basename(&words[first]))
    {
        (first + 1..words.len())
            .filter(|&at| is_python_word(&words[at]))
            .collect()
    } else if is_python_word(&words[first]) {
        vec![first]
    } else {
        Vec::new()
    }
}

/// Checks a pattern's syntax, so a bad one fails the load as `Regex::new` did. The regex itself
/// compiles on the first match.
fn check_syntax(source: &str, pattern: &str, origin: &str) -> Result<(), String> {
    regex_syntax::Parser::new()
        .parse(pattern)
        .map(drop)
        .map_err(|error| format!("compiling {origin}: invalid regex {source}: {error}"))
}

/// Literals first, then regexes, each in file order. The origin names the file or the defaults in
/// any error.
fn compile(literals: &[String], regexes: &[String], origin: &str) -> Result<Vec<Pattern>, String> {
    let mut patterns = Vec::with_capacity(literals.len() + regexes.len());
    for source in literals {
        let words: Vec<String> = source.split_whitespace().map(str::to_owned).collect();
        if words.is_empty() {
            return Err(format!("compiling {origin}: empty pattern {source:?}"));
        }
        let text: Vec<String> = words.iter().map(|word| regex::escape(word)).collect();
        let text = text.join(r"\s*");
        check_syntax(source, &text, origin)?;
        patterns.push(Pattern {
            source: source.clone(),
            text,
            re: OnceLock::new(),
            words: Some(words),
        });
    }
    for source in regexes {
        check_syntax(source, source, origin)?;
        patterns.push(Pattern {
            source: source.clone(),
            text: source.clone(),
            re: OnceLock::new(),
            words: None,
        });
    }
    Ok(patterns)
}

/// Compiled patterns, keyed by pattern text. Each pattern compiles once per process, not once per
/// bash call or per session. A pattern that fails to compile is not cached, so its error reports on
/// every call. Each entry is shared through an `Arc`: a `Regex` clone gets its own cache pool, and
/// every lane's policy would otherwise hold one.
static COMPILED: Mutex<BTreeMap<String, Arc<Regex>>> = Mutex::new(BTreeMap::new());

/// The regex of `pattern`, compiled once per process. The secret patterns and the stream rule
/// conditions use it too, so a pattern that any of them uses compiles once per process.
pub fn shared_regex(pattern: &str) -> Result<Arc<Regex>, regex::Error> {
    let mut cache = COMPILED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(re) = cache.get(pattern) {
        return Ok(Arc::clone(re));
    }
    let re = Arc::new(Regex::new(pattern)?);
    cache.insert(pattern.to_owned(), Arc::clone(&re));
    Ok(re)
}

/// The source of the first pattern that matches. A literal matches a parsed bash command by its
/// program words when the reading has them, else `text`, one of the reading's texts. A regex always
/// matches `text`.
fn first_match<'a>(
    patterns: &'a [Pattern],
    reading: &Reading,
    text: &str,
    wrappers: &[String],
) -> Option<&'a str> {
    let program = reading.program();
    patterns
        .iter()
        .find(|pattern| match (&pattern.words, &program) {
            (Some(words), Some(simples)) => simples
                .iter()
                .any(|simple| literal_matches(words, &simple.words, wrappers)),
            _ => pattern.is_match(text),
        })
        .map(|pattern| pattern.source.as_str())
}

/// [`first_match`] for deny patterns: on `reading.text`, then on `reading.deny_text`, so unmasking a
/// stored value never hides what the masked text shows, then the literals on each value handed on.
fn deny_match<'a>(
    patterns: &'a [Pattern],
    reading: &Reading,
    wrappers: &[String],
) -> Option<&'a str> {
    first_match(patterns, reading, &reading.text, wrappers)
        .or_else(|| first_match(patterns, reading, reading.deny_text()?, wrappers))
        .or_else(|| handed_match(patterns, reading, wrappers))
}

/// The first literal that matches a value of [`Parsed::handed`], read as the command a program may run
/// it as. A regex has already seen the value in `deny_text`.
fn handed_match<'a>(
    patterns: &'a [Pattern],
    reading: &Reading,
    wrappers: &[String],
) -> Option<&'a str> {
    reading.handed.iter().find_map(|value| {
        let program = value.program();
        patterns
            .iter()
            .find(|pattern| match (&pattern.words, &program) {
                (Some(words), Some(simples)) => simples
                    .iter()
                    .any(|simple| literal_matches(words, &simple.words, wrappers)),
                (Some(_), None) => pattern.is_match(&value.text),
                (None, _) => false,
            })
            .map(|pattern| pattern.source.as_str())
            .or_else(|| handed_match(patterns, value, wrappers))
    })
}

impl DeleteRoot {
    fn parse(source: &str, origin: &str) -> Result<Self, String> {
        match source {
            "{cwd}" => Ok(Self::Cwd),
            "{tempDir}" => Ok(Self::TempDir),
            "{laneFolder}" => Ok(Self::LaneFolder),
            "{lanesDir}" => Ok(Self::LanesDir),
            _ => {
                if let Some(rel) = source.strip_prefix("{agentDir}") {
                    // Only names below the agent dir: `join` would replace it with an absolute path, and
                    // `..` would leave it. A `.` is allowed beside a name, never alone: alone it is the
                    // agent dir itself.
                    let plain = rel.strip_prefix('/').filter(|rel| {
                        let parts: Vec<_> = Path::new(rel).components().collect();
                        parts
                            .iter()
                            .any(|part| matches!(part, std::path::Component::Normal(_)))
                            && parts.iter().all(|part| {
                                matches!(
                                    part,
                                    std::path::Component::Normal(_) | std::path::Component::CurDir
                                )
                            })
                    });
                    return match plain {
                        Some(rel) => Ok(Self::AgentDir(PathBuf::from(rel))),
                        None => Err(format!(
                            "compiling {origin}: no plain relative path under {source:?}: use {{agentDir}}/<path>"
                        )),
                    };
                }
                if let Some(name) = source
                    .strip_prefix("{env:")
                    .and_then(|r| r.strip_suffix('}'))
                {
                    if name.is_empty() {
                        return Err(format!("compiling {origin}: empty variable in {source:?}"));
                    }
                    return Ok(Self::Env(name.to_owned()));
                }
                if source.starts_with('{') && source.ends_with('}') {
                    return Err(format!(
                        "compiling {origin}: unknown delete root {source:?}: use {{cwd}}, {{tempDir}}, {{laneFolder}}, {{lanesDir}} or {{env:NAME}}"
                    ));
                }
                Ok(Self::Path(PathBuf::from(source)))
            }
        }
    }

    /// The absolute path this root names, or `None` when it names a variable that is not set.
    fn resolve(
        &self,
        places: &Places<'_>,
        agent_dir: Option<&Path>,
        lane_folder: Option<&Path>,
        lanes_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        match self {
            Self::Cwd => places.session().map(Path::to_path_buf),
            Self::TempDir => physical(&std::env::temp_dir()),
            Self::AgentDir(rel) => physical(&agent_dir?.join(rel)),
            Self::LaneFolder => physical(lane_folder?),
            Self::LanesDir => physical(lanes_dir?),
            Self::Env(name) => std::env::var_os(name).and_then(|value| physical(Path::new(&value))),
            Self::Path(path) if path.is_absolute() => physical(path),
            Self::Path(path) => physical(&places.cwd.join(path)),
        }
    }
}

/// `blocked by deny policy: recursive force delete of <target> (resolves to <path>): it may delete
/// only inside <roots>`. The roots and the path are both the places on disk, so a spelling through a
/// symlink reads the same as the place it names.
fn delete_refusal(target: &str, path: &Path, ctx: &Scan<'_>) -> String {
    let roots: Vec<String> = ctx
        .roots
        .iter()
        .chain(ctx.lane_roots)
        .map(|root| root.display().to_string())
        .collect();
    let holds_home = ctx
        .session
        .is_some_and(|session| ctx.guarded().home.iter().any(|home| within(home, session)));
    let withheld = if holds_home {
        "; the session directory is the home folder or above it, so it gives no delete permission for what is directly in it or in the home folder"
    } else {
        ""
    };
    format!(
        "blocked by deny policy: recursive force delete of {target} (resolves to {}): it may delete only inside {}{withheld}",
        path.display(),
        roots.join(", ")
    )
}

/// The variables a call names: its `env` pairs first, then the process environment. The bash
/// schema has no `unset` list, so no name is hidden from the process environment.
fn call_lookup(args: &Value) -> impl Fn(&str) -> Option<String> + '_ {
    let env = args.get("env").and_then(Value::as_object);
    move |name: &str| match env.and_then(|env| env.get(name)).and_then(Value::as_str) {
        Some(value) => Some(value.to_owned()),
        None => std::env::var(name).ok(),
    }
}

/// The directory a bash call's `cwd` argument starts the shell in. BashTool expands it with its own
/// rules (`frank-fs` `expand_path`): a leading `@` is dropped, `file://` becomes a path, unicode
/// spaces become spaces, and `~` is the process home. This gate does not carry those rules, so a form
/// they touch is unplaceable. A `user@host:` prefix runs on another machine, which no local root covers.
fn bash_cwd(dir: &str, cwd: &Path) -> Option<PathBuf> {
    if let Some((host, _)) = dir.split_once(':')
        && host.contains('@')
    {
        return None;
    }
    if dir.starts_with('@')
        || dir.contains("://")
        || dir.chars().any(|c| c.is_whitespace() && c != ' ')
    {
        return None;
    }
    let expanded = match dir.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", std::env::var("HOME").ok()?)
        }
        Some(_) => return None,
        None => dir.to_owned(),
    };
    let path = Path::new(&expanded);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    physical(&joined)
}

/// The absolute path a target names. `~` and `~/...` expand HOME, and a relative path is taken
/// against `cwd`, unfolded. A delete reads it with [`physical_target`], which follows the links the
/// kernel would; a `cd` folds it with [`normalize`], as the shell's logical directory does. `None`
/// when the path cannot be placed: `~name`, HOME unset, or a relative path with no known `cwd`.
fn resolve_target(
    target: &str,
    cwd: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let expanded = match target.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", lookup("HOME")?)
        }
        Some(_) => return None,
        None => target.to_owned(),
    };
    if unknown(&expanded) {
        return None;
    }
    let path = Path::new(&expanded);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        cwd.map(|cwd| cwd.join(path))
    }
}

/// A `cd` target: the logical directory bash keeps (the target folded as text onto the directory it
/// starts from), whether the target's text has a `..`, and whether its flags ask for the physical
/// directory.
struct CdTarget {
    logical: PathBuf,
    /// The target joined to its base and not folded: under `-P` the kernel folds `..` after the links.
    raw: PathBuf,
    dotdot: bool,
    physical_mode: bool,
}

/// The directory a `cd` or `pushd` moves to, or `None` when this scanner cannot tell. Its flags are
/// skipped as `builtin cd` reads them. A `cd` with no argument goes to HOME, and a `pushd` with none
/// is not known. A relative target is taken from `cwd` unless CDPATH is set, since bash searches
/// CDPATH for it. `physical_mode` is set by the last of `-L` and `-P`, and then the target is taken from the physical
/// place, as the kernel reads it.
fn cd_target(
    simple: &Simple,
    here: Option<&Dir>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<CdTarget> {
    let words = simple.words.as_slice();
    if words.iter().any(|word| unknown(word))
        || simple.expansions.iter().any(|e| *e != Expansion::Literal)
    {
        return None;
    }
    let mut args = &words[1..];
    // The last of `-L` and `-P` sets the mode. `-e` fails the `cd` unless the mode is physical, so without
    // `-P` it is unknown here, and `-@` leaves the mode alone.
    let mut physical_mode = false;
    let mut e_flag = false;
    while let Some(first) = args.first()
        && matches!(first.as_str(), "-L" | "-P" | "-e" | "-@")
    {
        match first.as_str() {
            "-L" => physical_mode = false,
            "-P" => physical_mode = true,
            "-e" => e_flag = true,
            _ => {}
        }
        args = &args[1..];
    }
    if e_flag && !physical_mode {
        return None;
    }
    if args.first().is_some_and(|arg| arg == "--") {
        args = &args[1..];
    }
    let base = here.map(|dir| {
        if physical_mode {
            dir.physical.as_path()
        } else {
            dir.logical.as_path()
        }
    });
    let target = |arg: &str| -> Option<CdTarget> {
        let raw = resolve_target(arg, base, lookup)?;
        Some(CdTarget {
            logical: normalize(&raw),
            raw,
            dotdot: arg.split('/').any(|part| part == ".."),
            physical_mode,
        })
    };
    match args {
        [] if words[0] == "pushd" => None,
        [] => target("~"),
        [arg]
            if arg == "-"
                || arg.starts_with('-')
                || (words[0] == "pushd" && arg.starts_with('+')) =>
        {
            None
        }
        [arg] => {
            // Bash expands a glob operand before `cd` reads it, so the path is not the one written.
            if arg.contains(['*', '?', '[']) {
                return None;
            }
            let relative = !arg.starts_with('/') && !arg.starts_with('~');
            if relative && lookup("CDPATH").is_some_and(|path| !path.is_empty()) {
                return None;
            }
            target(arg)
        }
        _ => None,
    }
}

/// The last component of a program word: `/usr/bin/rm` is `rm`.
fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// What a tool call would run, read once for every pattern.
struct Reading {
    /// The bash command as the scanner read it. `None` for another tool, and for text the scanner
    /// cannot read: it ends inside a quote or a substitution, or nests deeper than [`MAX_NESTING`].
    parsed: Option<Parsed>,
    /// The text a regex is matched against, with each run of whitespace collapsed. A bash command
    /// that parses and hands no text to a shell has its data blanked first (see [`Parsed::data`]), so
    /// a pattern sees what the command runs and not the words a quoted argument or a heredoc carries.
    /// Any other text is as written.
    text: String,
    /// `text` with the values of [`Parsed::run_values`] as written, heredoc bodies and the arguments of
    /// nested substitutions aside, which the deny patterns match besides `text`. `None` when no value is
    /// run.
    deny_text: Option<String>,
    /// Each value of [`Parsed::handed`], read as a command of its own.
    handed: Vec<Reading>,
    /// The text as written, whitespace collapsed and nothing blanked. The unreadable fallback of a
    /// delete is matched on it, so a quoted flag or target cannot hide a delete the scanner could not read.
    raw: String,
}

impl Reading {
    fn new(
        tool_name: &str,
        text: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
        wrappers: &[String],
    ) -> Self {
        let parsed = if tool_name == "bash" {
            parse_commands(text, lookup, wrappers)
        } else {
            None
        };
        let seen = match &parsed {
            Some(parsed) if !parsed.runs_text => mask(text, &parsed.data),
            // Arithmetic and `[[ ]]` comparisons are read the same whatever the command runs, so they are
            // blanked even when the text is kept for a command that may run text as code.
            Some(parsed) => mask(text, &parsed.inert),
            _ => text.to_owned(),
        };
        let deny_text = parsed
            .as_ref()
            .filter(|parsed| !parsed.runs_text && !parsed.run_values.is_empty())
            .map(|parsed| {
                let data: Vec<Range<usize>> = parsed
                    .data
                    .iter()
                    .filter(|span| {
                        let in_any = |spans: &[Range<usize>]| {
                            spans.iter().any(|s| s.contains(&span.start))
                        };
                        in_any(&parsed.bodies)
                            || in_any(&parsed.inert)
                            || !parsed.run_values.iter().any(|value| {
                                value.contains(&span.start)
                                    && !parsed.substitutions.iter().any(|sub| {
                                        value.contains(&sub.start) && sub.contains(&span.start)
                                    })
                            })
                    })
                    .cloned()
                    .collect();
                collapse_whitespace(&mask(text, &data))
            });
        let handed = parsed.as_ref().map_or_else(Vec::new, |parsed| {
            let read = |value: &String| Self::new("bash", value, lookup, wrappers);
            parsed.handed.iter().map(read).collect()
        });
        Self {
            deny_text,
            handed,
            text: collapse_whitespace(&seen),
            raw: collapse_whitespace(text),
            parsed,
        }
    }

    /// The second text the deny patterns match, `None` when no value is run.
    fn deny_text(&self) -> Option<&str> {
        self.deny_text.as_deref()
    }

    /// The simple commands a literal pattern is matched against, substitutions included. `None`
    /// when the text is matched as text instead: a command that does not parse, or one that hands
    /// text to a shell or `eval`, whose text is what runs, or a tool that is not bash.
    fn program(&self) -> Option<Vec<&Simple>> {
        self.parsed
            .as_ref()
            .filter(|parsed| !parsed.runs_text)
            .map(Parsed::all)
    }
}

/// The text with the spans of `data` blanked. A span is a run of characters, not bytes.
fn mask(text: &str, data: &[Range<usize>]) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    for span in data {
        if let Some(run) = chars.get_mut(span.clone()) {
            run.fill(MASKED);
        }
    }
    chars.into_iter().collect()
}

/// The command text after each word that leads to a program, from the start of each command in `text`: a
/// wrapper such as `sudo` or `eval`, a shell, an option or an assignment, and the one word after a wrapper or
/// an option as its operand (`timeout 5`, `sudo -u root`). `eval kill -9 $(pgrep -f x)` gives
/// `kill -9 $(pgrep -f x)`, which a refuse rule is matched against as well as the whole text. The text is the
/// one the command matches, so a substitution is kept and a quoted or heredoc word a data program receives is blanked.
/// A shell's script arguments and the name after `command -v` are not commands.
///
/// The text a stored shell alias may run (see [`alias_starts`]) is returned as well, and is read like any
/// command, wrappers and assignments stripped.
fn wrapped_texts<'a>(text: &'a str, wrappers: &[String]) -> Vec<&'a str> {
    let alias = alias_starts(text);
    let mut texts: Vec<&str> = alias.iter().map(|&at| trim_lead(&text[at..])).collect();
    for start in command_starts(text).chain(alias) {
        let mut rest = &text[start..];
        let mut operand = false;
        // Reading a shell's options, the next word may be an option's value, reading `command`'s options.
        let mut shell_options = false;
        let mut option_value = false;
        let mut command_options = false;
        loop {
            let trimmed = trim_lead(rest);
            let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
            let word = &trimmed[..end];
            let program = basename(word);
            let bare = word.trim_end_matches(['\'', '"']);
            let option = bare.starts_with('-') || (shell_options && bare.starts_with('+'));
            // `command -v name` only looks the name up.
            if command_options && short_flags(bare).is_some_and(|flags| flags.contains(['v', 'V']))
            {
                break;
            }
            if shell_options && !option {
                if word.contains(['<', '>', '$', '`'])
                    || word.starts_with('\\')
                    || wrappers.iter().any(|wrapper| wrapper == program)
                {
                    // A redirection or expansion may feed the shell a command, and a script named like a
                    // wrapper (`/usr/bin/command`) runs its arguments: stop reading options.
                    shell_options = false;
                } else if option_value {
                    option_value = false;
                } else if !word.is_empty() {
                    // The script: the words after it are its arguments.
                    break;
                }
            }
            let leads = option
                || is_assignment(word)
                || SHELLS.contains(&program)
                || wrappers.iter().any(|wrapper| wrapper == program);
            if !leads && !(operand && !word.is_empty()) {
                break;
            }
            operand = leads && !is_assignment(word) && word != "env";
            rest = &trimmed[end..];
            texts.push(trim_lead(rest));
            if !option {
                command_options = program == "command";
                if SHELLS.contains(&program) && !matches!(program, "eval" | "busybox") {
                    shell_options = true;
                    option_value = false;
                }
                continue;
            }
            if bare == "--" {
                command_options = false;
            }
            if !shell_options {
                continue;
            }
            if short_flags(bare).is_some_and(|flags| flags.contains(['c', 'C']))
                || bare.starts_with("--command")
                || bare.starts_with("--init-command")
            {
                // The next words are a command string.
                shell_options = false;
            } else {
                option_value = bare
                    .strip_prefix("--")
                    .is_some_and(|name| !name.is_empty() && !name.contains('='))
                    || short_flags(bare)
                        .or_else(|| bare.strip_prefix('+'))
                        .is_some_and(|flags| flags.ends_with(['o', 'O', 'd', 'f']));
            }
        }
    }
    texts
}

/// The characters after which a command may start.
const SEPARATORS: &str = ";&|(\n`{";

/// The byte offsets of the start of `text` and of the text after each of the [`SEPARATORS`].
fn command_starts(text: &str) -> impl Iterator<Item = usize> {
    std::iter::once(0).chain(
        text.char_indices()
            .filter(|(_, ch)| SEPARATORS.contains(*ch))
            .map(|(at, ch)| at + ch.len_utf8()),
    )
}

/// The byte offsets where `text` may hold shell text that a gh alias stores (see [`stores_shell_alias`]):
/// after every `!`, and after every whitespace too for a `--shell` alias. All of `text` is offered, as a pipe
/// or a heredoc carries the alias outside the gh command.
fn alias_starts(text: &str) -> Vec<usize> {
    let (mut stored, mut shell) = (false, false);
    for start in command_starts(text) {
        // A separator that is quoted or escaped does not end the command: `'a | b' --shell` and a `\`-newline
        // continuation keep their flag.
        let mut quote = None;
        let mut escaped = false;
        let end = text[start..].find(|ch: char| {
            if escaped {
                escaped = false;
                return false;
            }
            if ch == '\\' && quote != Some('\'') {
                escaped = true;
                return false;
            }
            match quote {
                Some(open) if ch == open => quote = None,
                Some(_) => {}
                None if ch == '\'' || ch == '"' => quote = Some(ch),
                None => return SEPARATORS.contains(ch),
            }
            false
        });
        let command = end.map_or(&text[start..], |end| &text[start..start + end]);
        if !command.contains("alias") {
            continue;
        }
        let words: Vec<&str> = command
            .split_whitespace()
            .map(|word| word.trim_matches(['\'', '"']))
            .filter(|word| *word != "\\")
            .collect();
        if let Some(at) = (0..words.len())
            .find(|&at| basename(words[at]) == "gh" && stores_shell_alias(&words[at..]))
        {
            stored = true;
            shell |= words[at..].iter().any(|word| is_shell_flag(word));
        }
    }
    let mut starts = Vec::new();
    if stored {
        starts.extend(text.match_indices('!').map(|(at, _)| at + 1));
    }
    if shell {
        starts.extend(
            text.char_indices()
                .filter(|(_, ch)| ch.is_whitespace())
                .map(|(at, ch)| at + ch.len_utf8()),
        );
    }
    starts
}

/// Whether a word is the flag of `gh alias set` that makes the alias run in a shell, with or without a value.
fn is_shell_flag(word: &str) -> bool {
    matches!(word, "--shell" | "-s") || word.starts_with("--shell=") || word.starts_with("-s=")
}

/// Whether the words from a `gh` program word on store an alias that gh may run as shell. The first two words
/// that are not options are `alias` and then `import`, or `set` with a `!` text, a text taken from stdin (`-`)
/// or a shell flag (see [`is_shell_flag`]). `-R`, `--repo` and `--hostname` take the next word as their value.
fn stores_shell_alias<S: AsRef<str>>(words: &[S]) -> bool {
    let mut rest = words.iter().skip(1).map(AsRef::as_ref);
    let mut named = std::iter::from_fn(|| {
        loop {
            let word = rest.next()?;
            if matches!(word, "-R" | "--repo" | "--hostname") {
                rest.next();
            } else if !word.starts_with('-') {
                return Some(word);
            }
        }
    });
    if named.next() != Some("alias") {
        return false;
    }
    match named.next() {
        Some("import") => true,
        Some("set") => words
            .iter()
            .map(AsRef::as_ref)
            .any(|word| word.starts_with('!') || word == "-" || is_shell_flag(word)),
        _ => false,
    }
}

/// The letters of a single-dash option cluster: `lc` of `-lc`.
fn short_flags(word: &str) -> Option<&str> {
    word.strip_prefix('-')
        .filter(|flags| !flags.starts_with('-'))
}

/// The text from its first word on, past the whitespace and quote marks a shell skips before a word.
fn trim_lead(text: &str) -> &str {
    text.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\'' || ch == '"')
}

/// Whether a literal matches one simple command. The program word is the first word after leading
/// `NAME=value` assignments. A literal may start at that word, or, when the command starts with a
/// wrapper such as `sudo` or `env`, at any later word. A program word matches the literal's first
/// word when its basename is that word, or starts with it and a `.` (`mkfs` matches `mkfs.ext4`). The
/// literal's later words must each start the word after the program in turn.
fn literal_matches(literal: &[String], words: &[String], wrappers: &[String]) -> bool {
    let words = &words[words.iter().take_while(|word| is_assignment(word)).count()..];
    let wrapped = words
        .first()
        .is_some_and(|first| wrappers.iter().any(|wrapper| wrapper == basename(first)));
    let starts = if wrapped {
        0..words.len()
    } else {
        0..words.len().min(1)
    };
    starts
        .into_iter()
        .any(|start| program_at(literal, words, start))
}

fn program_at(literal: &[String], words: &[String], start: usize) -> bool {
    let Some(program) = words.get(start) else {
        return false;
    };
    let names_program = basename(program)
        .strip_prefix(literal[0].as_str())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
    names_program
        && literal[1..].iter().enumerate().all(|(k, word)| {
            words
                .get(start + 1 + k)
                .is_some_and(|arg| arg.starts_with(word.as_str()))
        })
}

/// `NAME=value` or `NAME+=value`: a name a shell reads as an assignment before a command.
fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    // `NAME+=value` appends, and assigns as `=` does.
    let name = name.strip_suffix('+').unwrap_or(name);
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The value a command's word reads for `name`. `PWD` and `OLDPWD` are the shell's own, not the
/// process's, and a name the command assigns, exports, unsets or reads may hold another value once the
/// command has run, so the process environment does not say what the word holds: such a name is
/// unknown. The word then holds [`UNKNOWN`] followed by the name, so a delete that names it is unreadable,
/// and a `for` loop variable can be recognised (see [`loop_ref`]).
fn command_value(
    name: &str,
    touched: &BTreeSet<String>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if special(name) || touched.contains(name) || touched.contains(EVERY_NAME) {
        Some(format!("{UNKNOWN}{name}{UNKNOWN}"))
    } else {
        lookup(name)
    }
}

/// The names the shell itself sets as it runs, so the process environment does not hold their value:
/// `PWD` and `OLDPWD`, `$_` (the last argument of the previous command), `REPLY`, `RANDOM`, `LINENO`,
/// `SECONDS`, and the `BASH_*` names.
fn special(name: &str) -> bool {
    matches!(
        name,
        "PWD" | "OLDPWD" | "_" | "REPLY" | "RANDOM" | "LINENO" | "SECONDS" | "DIRSTACK" | "BASH"
    ) || name.starts_with("BASH_")
}

/// Whether a word is a shell variable name: letters, digits and `_`, not starting with a digit.
fn is_plain_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The variable a word stands for when it is [`command_value`] of a name the command sets: `UNKNOWN`
/// followed by the name. A `for` loop reads its own variable this way.
fn loop_ref(word: &str) -> Option<&str> {
    word.strip_prefix(UNKNOWN)?
        .strip_suffix(UNKNOWN)
        .filter(|name| is_plain_name(name))
}

/// Whether a word is the variable of the `for` loop being read, see [`loop_ref`].
fn is_loop_word(word: &str, loop_var: Option<&str>) -> bool {
    loop_var.is_some_and(|name| loop_ref(word) == Some(name))
}

/// A word as a refusal shows it: a variable a loop sets as `$NAME`, any other unknown value as `$?`.
fn shown(word: &str) -> String {
    match loop_ref(word) {
        Some(name) => format!("${name}"),
        None => word.replace(UNKNOWN, "$?"),
    }
}

/// The entry of `touched` that makes every name unknown: a command runs text the gate does not read
/// (`eval`, `source`, a shell), sets `IFS`, or sets a name the gate cannot spell.
const EVERY_NAME: &str = "\0";

/// Records a name a command sets, or [`EVERY_NAME`] for a name it cannot spell or for `IFS`. An empty
/// name (the `=` of `[ "$a" = b ]`) sets nothing.
fn note_name(touched: &mut BTreeSet<String>, name: &str) {
    if name.contains(UNKNOWN) || name == "IFS" {
        touched.insert(EVERY_NAME.to_owned());
    } else if is_plain_name(name) {
        touched.insert(name.to_owned());
    }
}

/// The names one simple command sets, under any spelling: an assignment word, a word after a setting
/// builtin wherever it stands (`command export`, `builtin read`), a nameref's target (`declare -n
/// ref=X` sets `X`'s name as well), and every name when the command runs text the gate does not read.
fn note_command_names(
    touched: &mut BTreeSet<String>,
    words: &[String],
    expansions: &[Expansion],
    wrappers: &[String],
) {
    if runs_shell(words, wrappers) || matches!(program_word(words), Some("source" | ".")) {
        touched.insert(EVERY_NAME.to_owned());
    }
    // `(( NAME = value ))`, `(( NAME *= 2 ))` and `(( NAME++ ))` read the name as a word of their own
    // before an operator, or with `++` or `--` attached, so each name they set is recorded.
    for (at, word) in words.iter().enumerate() {
        if let Some(name) = arithmetic_name(word) {
            note_name(touched, name);
        }
        if let Some(op) = words.get(at + 1)
            && ARITHMETIC_ASSIGNMENTS.contains(&op.as_str())
            && is_plain_name(word)
        {
            note_name(touched, word);
        }
    }
    for word in words.iter().filter(|word| word.contains('=')) {
        note_name(touched, assigned_name(word));
    }
    // bash sets a name with printf only when `-v` stands before the format, so a format known to be
    // no option (an unquoted brace list or glob may become one) sets nothing.
    let sets = words.iter().enumerate().any(|(at, word)| {
        SETTERS.contains(&word.as_str())
            && !(word == "printf"
                && expansions.get(at + 1) == Some(&Expansion::Literal)
                && words
                    .get(at + 1)
                    .is_some_and(|first| !first.contains(UNKNOWN) && !first.starts_with('-')))
    });
    if sets {
        for word in words.iter().filter(|word| !word.starts_with('-')) {
            match word.split_once('=') {
                Some((name, value)) => {
                    note_name(touched, name);
                    if !value.is_empty()
                        && (value.contains(UNKNOWN)
                            || value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                    {
                        note_name(touched, value);
                    }
                }
                None => note_name(touched, assigned_name(word)),
            }
        }
    }
}

/// Programs that create a link or a directory: a delete below a path one of them writes may reach a link
/// it made. `ln`, `cp`, `mv`, `rsync` and `ditto` can write a link; `tar` and `unzip` write an archive's
/// links; `mkdir` makes a directory a later command can fill.
const LINK_MAKERS: [&str; 9] = [
    "cp", "ditto", "install", "ln", "mkdir", "mv", "rsync", "tar", "unzip",
];

/// The places a simple command makes, when it is a link maker: its program word, or the first maker word
/// behind a wrapper (`env ln`, `find -exec mv`). Each place is a destination operand as written, or `None`
/// when the operands do not say where it writes (`-t DIR`, an archive). `None` when the command makes none.
/// Interpreters are not makers: a script's effect is a documented limit.
fn makes(simple: &Simple, wrappers: &[String]) -> Option<Vec<Option<String>>> {
    let words = simple.words.as_slice();
    let first = words.first()?;
    let at = if LINK_MAKERS.contains(&basename(first)) {
        0
    } else if wrappers.iter().any(|wrapper| wrapper == basename(first)) {
        1 + words[1..]
            .iter()
            .position(|word| LINK_MAKERS.contains(&basename(word)))?
    } else {
        return None;
    };
    let name = basename(&words[at]);
    let args = &words[at + 1..];
    let operands: Vec<&String> = args
        .iter()
        .filter(|word| !word.starts_with('-') && !matches!(word.as_str(), ";" | "+"))
        .collect();
    // `xargs` and `find -exec` take the names they make from another command, which the gate cannot read.
    let fed = words[..at]
        .iter()
        .any(|word| matches!(basename(word), "xargs" | "find"))
        || args.iter().any(|word| word == "{}");
    if fed
        || matches!(name, "tar" | "unzip")
        || args
            .iter()
            .any(|word| word == "-t" || is_long_prefix_word(word, "--target-directory"))
    {
        return Some(vec![None]);
    }
    if name == "mkdir" {
        return Some(operands.iter().map(|op| Some((*op).clone())).collect());
    }
    if name == "ln" && operands.len() == 1 {
        // `ln -s TARGET` makes a link named after TARGET, in the directory the shell is in.
        return Some(vec![Some(format!("./{}", basename(operands[0])))]);
    }
    Some(vec![operands.last().map(|op| (*op).clone())])
}

/// The shell keywords that open or close a compound command and run no program of their own. The commands
/// inside them are simple commands of their own, so a write redirect may share a command with them. A keyword
/// is reserved only as the first unquoted word of its command, see [`Simple::reserved`].
/// Every place the command makes, for a command whose order cannot be read off its text. A destination
/// that is not an absolute path as written is `Anywhere`.
fn all_makes(parsed: &Parsed, wrappers: &[String]) -> Vec<Made> {
    parsed
        .all()
        .into_iter()
        .filter_map(|simple| makes(simple, wrappers))
        .flatten()
        .map(|dest| match dest {
            Some(raw) if !unknown(&raw) && Path::new(&raw).is_absolute() => {
                Made::At(normalize(Path::new(&raw)))
            }
            _ => Made::Anywhere,
        })
        .collect()
}

/// Whether the order of the command is not the order of its text: a loop, a pipe or a `&` may run its
/// commands in another order. `text` is the command with the data a data program receives blanked, so a loop keyword in
/// data does not count.
fn out_of_order(parsed: &Parsed, text: &str) -> bool {
    // A process substitution runs beside the command it sits in, as a pipe does.
    let beside = parsed
        .all()
        .iter()
        .any(|simple| matches!(simple.end, End::Pipe | End::Bg))
        || text.contains("<(")
        || text.contains(">(");
    loops(text) || beside
}

/// Whether the text holds a loop keyword, read with the data a data program receives blanked.
fn loops(text: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|word| matches!(word, "do" | "done" | "while" | "until" | "for" | "select"))
}

/// Whether a simple command may move the directory the shell is in: `cd`, `pushd` or `popd`, a shell or
/// `eval` that may run one, a builtin that runs another command, or a program the gate cannot name.
fn moves_directory(simple: &Simple, wrappers: &[String]) -> bool {
    let program = program_word(&simple.words);
    simple.expansions[0] != Expansion::Literal
        || runs_shell(&simple.words, wrappers)
        || program.is_some_and(unknown)
        || simple
            .words
            .iter()
            .skip_while(|word| !matches!(word.as_str(), "command" | "builtin"))
            .any(|word| {
                matches!(
                    word.as_str(),
                    "cd" | "pushd" | "popd" | "eval" | "source" | "."
                )
            })
        || matches!(
            program,
            Some(
                "cd" | "pushd"
                    | "popd"
                    | "eval"
                    | "source"
                    | "."
                    | "builtin"
                    | "command"
                    | "enable"
                    | "shopt"
                    | "set"
            )
        )
}

/// Why every recursive force delete in a command is refused, when the command may fold a `cd` into a
/// variable (`cdable_vars` under `shopt`), or runs text the gate does not read (`source`, `.`, `trap`).
/// Only the program word counts: `git add .` runs nothing. `None` when neither holds.
fn blanket_reason(parsed: &Parsed, text: &str, wrappers: &[String]) -> Option<&'static str> {
    let simples = parsed.all();
    if loops(text)
        && simples
            .iter()
            .any(|simple| moves_directory(simple, wrappers))
    {
        return Some("a loop may change the directory a delete runs in (cd in a loop)");
    }
    if simples
        .iter()
        .any(|simple| match program_word(&simple.words) {
            Some("shopt") => simple
                .words
                .iter()
                .any(|word| word == "cdable_vars" || unknown(word)),
            Some("enable") => simple.words.iter().any(|word| unknown(word)),
            _ => false,
        })
    {
        return Some("the shell may fold a cd into a variable (cdable_vars)");
    }
    if simples
        .iter()
        .any(|simple| matches!(program_word(&simple.words), Some("source" | "." | "trap")))
    {
        return Some("the command runs text the gate does not read (source, ., trap)");
    }
    None
}

/// Whether the shell options that make `cd` physical may be set: the command runs `set` or `shopt`, or
/// assigns `SHELLOPTS` or `BASHOPTS`, or the process environment holds one. A name the command sets to an
/// unknown value counts as well.
fn shell_options_set(parsed: &Parsed, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    parsed
        .all()
        .iter()
        .any(|simple| matches!(program_word(&simple.words), Some("set" | "shopt")))
        || parsed.touched.contains(EVERY_NAME)
        || ["SHELLOPTS", "BASHOPTS"].iter().any(|name| {
            parsed.touched.contains(*name) || lookup(name).is_some_and(|value| !value.is_empty())
        })
}

/// The index of a simple command's program word: its first word after `NAME=value` assignments,
/// `builtin` and `command`, and the `--` or `-p` after either. `-v` and `-V` only look a name up, so
/// they stay the program word.
fn program_index(words: &[String]) -> Option<usize> {
    let mut behind = false;
    words.iter().position(|word| {
        if matches!(word.as_str(), "builtin" | "command") {
            behind = true;
            return false;
        }
        let option = behind
            && (word == "--"
                || word
                    .strip_prefix('-')
                    .is_some_and(|flags| !flags.is_empty() && flags.bytes().all(|b| b == b'p')));
        !is_assignment(word) && !option
    })
}

/// The program word of a simple command, see [`program_index`].
fn program_word(words: &[String]) -> Option<&str> {
    program_index(words).map(|at| words[at].as_str())
}

/// Whether a simple command runs a shell or `eval` as its program, or a wrapper runs one (`sudo sh -c`,
/// `find -exec sh`), or it stores a gh alias that gh may run as shell (see [`stores_shell_alias`]). What such a
/// command runs is text the gate does not read.
fn runs_shell(words: &[String], wrappers: &[String]) -> bool {
    let Some(at) = program_index(words) else {
        return false;
    };
    let program = basename(&words[at]);
    SHELLS.contains(&program)
        || (program == "gh" && stores_shell_alias(&words[at..]))
        || (wrappers.iter().any(|wrapper| wrapper == program)
            && (at + 1..words.len()).any(|later| {
                let name = basename(&words[later]);
                SHELLS.contains(&name) || (name == "gh" && stores_shell_alias(&words[later..]))
            }))
}

/// The operators of an arithmetic assignment that follow the name they set, as `(( NAME op= value ))`.
const ARITHMETIC_ASSIGNMENTS: [&str; 11] = [
    "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=",
];

/// The name a word sets with `++` or `--`, before or after it (`X++`, `--X`), or `None`.
fn arithmetic_name(word: &str) -> Option<&str> {
    let bare = word
        .strip_prefix("++")
        .or_else(|| word.strip_prefix("--"))
        .or_else(|| word.strip_suffix("++"))
        .or_else(|| word.strip_suffix("--"))?;
    is_plain_name(bare).then_some(bare)
}

/// The builtins whose arguments set the names they name (`export TMP=/etc`, `unset TMP`, `read TMP`).
const SETTERS: &[&str] = &[
    "declare",
    "export",
    "for",
    "getopts",
    "let",
    "local",
    "mapfile",
    "printf",
    "read",
    "readarray",
    "readonly",
    "select",
    "typeset",
    "unset",
];

/// The name an assignment word or a builtin's argument sets: `TMP` of `TMP=/etc`, `TMP+=x` or `TMP[1]=x`.
fn assigned_name(word: &str) -> &str {
    word.split(['=', '[', '+']).next().unwrap_or(word)
}

/// The place a `cd` reached, or `None` when the shell may have reached another. bash keeps the logical
/// directory (the target folded as text), and the kernel reads the physical place of it, which is where a
/// relative delete lands, so both are kept: `cd link && rm -rf sub` deletes inside the place `link` leads
/// to. `-P` or `-e` take the place the kernel reads for the target as written. A shell option the command
/// may set (`set -P`, `SHELLOPTS`) makes the mode unknown, so a target whose written path and logical path
/// name different places is unknown. A `..` whose logical directory does not exist is the one case bash
/// falls back to the physical path, so it is unknown.
fn cd_place(target: CdTarget, shell_opts: bool) -> Option<Dir> {
    if target.physical_mode {
        // `cd -P` makes the shell's directory the place the kernel reads, so the folds are the kernel's.
        return Some(Dir::at(physical(&target.raw)?));
    }
    let place = physical(&target.logical)?;
    // Under a shell option the mode is unknown, so the kernel may read the target as written: a link the
    // text folds away (`link/..`) then makes the place unknown.
    if shell_opts && physical(&target.raw)? != target.logical {
        return None;
    }
    if target.dotdot && !std::fs::metadata(&target.logical).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    Some(Dir {
        logical: target.logical,
        physical: place,
    })
}

/// Whether a `--` word names the long option `full`. GNU `rm` takes a unique prefix of a long option,
/// so `--recurs` and `--forc` are `--recursive` and `--force`. A prefix of fewer than three characters
/// is not counted.
fn is_long_option(word: &str, full: &str) -> bool {
    word.len() >= 3 && full.starts_with(word)
}

/// The path with each name spelled as the disk spells it. APFS and HFS+ match names without regard to
/// case, so `/private/TMP` is `/private/tmp` on disk, and a root and a target compare by the spelling
/// on disk. A link keeps its own spelling, because `canonicalize` would follow it to what it points
/// at. A name that does not exist is kept as written.
fn spelled_on_disk(path: PathBuf) -> PathBuf {
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if !meta.file_type().is_symlink() => std::fs::canonicalize(&path).unwrap_or(path),
        _ => path,
    }
}

/// The links one path may expand before the kernel refuses it as a loop (`ELOOP`). The limit is 40
/// on Linux and 32 on macOS; a higher limit only reads a loop the kernel would refuse as a place, and
/// deletes nothing.
const MAX_SYMLINK_EXPANSIONS: usize = 40;

/// The place an absolute path names on disk. Every symlink on the way is followed, whether its target
/// exists or not, so a dangling link names where it points, and a `..` folds after the links before
/// it, as the kernel reads it. A relative path folds as text. `None` when a link cannot be read or the
/// path expands more than [`MAX_SYMLINK_EXPANSIONS`] links, a loop: no place can be named, so the
/// caller refuses.
fn physical(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return Some(normalize(path));
    }
    let mut out = PathBuf::from("/");
    let mut pending = components_of(path);
    let mut expansions = 0;
    while let Some(name) = pending.pop_front() {
        if name == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&name);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&next).ok()?;
                expansions += 1;
                if expansions > MAX_SYMLINK_EXPANSIONS {
                    return None;
                }
                if target.is_absolute() {
                    out = PathBuf::from("/");
                }
                let mut expanded = components_of(&target);
                expanded.append(&mut pending);
                pending = expanded;
            }
            _ => out = spelled_on_disk(next),
        }
    }
    Some(out)
}

/// The normal names and `..` steps of a path, in order.
fn components_of(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some(OsString::from("..")),
            _ => None,
        })
        .collect()
}

/// The place a delete's target names, or `None` when it cannot be named. `rm` removes a symlink itself
/// and never what it points at, so the last name is not followed, unless the target ends in `/`, `.`
/// or `..`, where the name is a directory the kernel walks into. `joined` is the target as
/// [`resolve_target`] joined it.
fn physical_target(target: &str, joined: &Path) -> Option<PathBuf> {
    let last = target.rsplit('/').next().unwrap_or(target);
    if last.is_empty() || last == "." || last == ".." {
        return physical(joined);
    }
    match (joined.parent(), joined.file_name()) {
        (Some(parent), Some(name)) if joined.is_absolute() => {
            physical(parent).map(|dir| spelled_on_disk(dir.join(name)))
        }
        _ => physical(joined),
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// What one simple command does with `rm`.
enum RmCall {
    /// Not an `rm` invocation, so no delete to check.
    NotRm,
    /// An `rm` call with a recursive and a force flag: the targets it would delete, in order.
    Targets(Vec<String>),
    /// An `rm` call with a recursive and a force flag whose target the shell expands, so the place it
    /// deletes is not known. The first such target is named.
    Expands(String),
    /// An `rm` this scanner will not read: it is not the command's own executable (it sits behind a
    /// wrapper such as `sudo`, `env` or `xargs`, or inside `find -exec`), a shell may run it, or a
    /// word of the call has a value this scanner cannot know.
    Unreadable,
}

/// Programs that run a command string of their own, so what they run is not a simple command this
/// scanner can read.
const SHELLS: [&str; 11] = [
    "ash", "bash", "busybox", "csh", "dash", "eval", "fish", "ksh", "sh", "tcsh", "zsh",
];

/// The `rm` call a simple command is, reading its flags as `rm` does: a short run such as `-Rf` or
/// `-rvf`, the long `--recursive` and `--force`, and `--` before the first target.
fn rm_call(simple: &Simple, wrappers: &[String], loop_var: Option<&str>) -> RmCall {
    let segment = simple.words.as_slice();
    let Some(executable) = segment.first().map(String::as_str) else {
        return RmCall::NotRm;
    };
    // A program the gate cannot name (`$RM`, `$(command -v rm)`) is an `rm` when its flags are a
    // recursive force delete, and any other such call is unreadable.
    if unknown(executable) {
        return if flags_recursive_force(&segment[1..]) {
            RmCall::Expands(shown(executable))
        } else {
            RmCall::Unreadable
        };
    }
    // A program the shell may expand (`{r,m}m`, `r?`) may be `rm`, so it is read as one.
    let expanded_program = simple.expansions[0] != Expansion::Literal;
    if basename(executable) == "rm" || expanded_program {
        return rm_args(segment, &simple.expansions, expanded_program, loop_var);
    }
    if runs_text(simple, wrappers) {
        return RmCall::Unreadable;
    }
    // `rm` behind a wrapper (`sudo rm`, `xargs rm`, `find -exec rm`) is read from its name on.
    if let Some(at) = segment.iter().position(|word| basename(word) == "rm") {
        if segment[..at].iter().any(|word| unknown(word)) {
            return RmCall::Unreadable;
        }
        // `xargs` and `find -exec` supply the names `rm` deletes, which the gate cannot read.
        let fed = segment[..at]
            .iter()
            .find(|word| matches!(basename(word), "xargs" | "find"));
        return match (
            rm_args(&segment[at..], &simple.expansions[at..], false, loop_var),
            fed,
        ) {
            (RmCall::Targets(_), Some(feeder)) => RmCall::Expands(feeder.clone()),
            (call, _) => call,
        };
    }
    // A brace list the shell may spell as `rm` (`sudo {r,}m`) runs an `rm` the gate cannot name.
    let spelled = segment
        .iter()
        .zip(&simple.expansions)
        .find(|(word, expansion)| **expansion == Expansion::Brace && brace_may_be(word, "rm"));
    match spelled {
        Some((word, _)) => RmCall::Expands(word.clone()),
        None => RmCall::NotRm,
    }
}

/// The deletes an `rm` call makes, from its program word on: its targets when it has a recursive and a
/// force flag. `expanded_program` says the program word is one the shell may expand, so a call whose
/// flags do not show a recursive force delete is left to the text.
fn rm_args(
    words: &[String],
    expansions: &[Expansion],
    expanded_program: bool,
    loop_var: Option<&str>,
) -> RmCall {
    let mut recursive = false;
    let mut force = false;
    let mut flags_done = false;
    // The first word whose value the gate cannot know, other than a `for` loop's own variable; the targets;
    // and how many flag-position words are unknown.
    let mut unknown_word: Option<String> = None;
    let mut targets: Vec<(String, Expansion)> = Vec::new();
    let mut unknown_flags = 0usize;
    for (word, expansion) in words[1..].iter().zip(&expansions[1..]) {
        if !flags_done && word == "--" {
            flags_done = true;
        } else if !flags_done && may_be_flag(word, *expansion) {
            return RmCall::Expands(word.clone());
        } else if !flags_done && word.starts_with('-') && word.len() > 1 {
            if unknown(word) {
                unknown_flags += 1;
                unknown_word.get_or_insert_with(|| word.clone());
            } else if word.starts_with("--") {
                recursive |= is_long_option(word, "--recursive");
                force |= is_long_option(word, "--force");
            } else {
                // A brace list in a short flag group (`-{r,f}`) lists letters that the group is made of, so
                // the word reads as written.
                let flags = &word[1..];
                recursive |= flags.contains('r') || flags.contains('R');
                force |= flags.contains('f') || flags.contains('F');
            }
        } else {
            if unknown(word) && !is_loop_word(word, loop_var) {
                unknown_word.get_or_insert_with(|| word.clone());
            }
            targets.push((word.clone(), *expansion));
        }
    }
    if recursive && force {
        // With both flags, a word the gate cannot know may be the target, and a target the shell expands
        // names places the gate cannot read. The one exception is a `for` loop's own variable.
        if let Some(word) = unknown_word {
            return RmCall::Expands(word);
        }
        if let Some((word, _)) = targets.iter().find(|(_, e)| *e != Expansion::Literal) {
            return RmCall::Expands(word.clone());
        }
        return RmCall::Targets(targets.into_iter().map(|(word, _)| word).collect());
    }
    if expanded_program {
        return RmCall::Unreadable;
    }
    match unknown_word {
        None => RmCall::NotRm,
        // A word the gate cannot know may supply the missing flag, and a second word may be the target.
        Some(word) if targets.len() + unknown_flags >= 2 => RmCall::Expands(word),
        Some(_) => RmCall::Unreadable,
    }
}

/// Whether the flags among `words`, up to a `--`, carry both a recursive and a force flag, read as `rm`
/// reads them: a short run such as `-Rf`, or a long option or its unique prefix.
fn flags_recursive_force(words: &[String]) -> bool {
    let mut recursive = false;
    let mut force = false;
    for word in words.iter().take_while(|word| word.as_str() != "--") {
        if word.starts_with("--") {
            recursive |= is_long_option(word, "--recursive");
            force |= is_long_option(word, "--force");
        } else if let Some(flags) = word.strip_prefix('-') {
            recursive |= flags.contains(['r', 'R']);
            force |= flags.contains(['f', 'F']);
        }
    }
    recursive && force
}

/// Whether a word the shell expands may be a flag once expanded: a glob that starts with `-`, or a
/// brace list whose alternatives start with `-` (`{-R,-f}`, `--{recursive,force}`).
fn may_be_flag(word: &str, expansion: Expansion) -> bool {
    match expansion {
        Expansion::Literal => false,
        Expansion::Glob => word.starts_with('-'),
        Expansion::Brace => {
            let prefix = word.split('{').next().unwrap_or("");
            (prefix.is_empty() && word.contains('-')) || prefix.starts_with("--")
        }
    }
}

/// Whether one of the alternatives of the brace list in `word` is `name`, read as the word the shell
/// would make of it. Only the first list is read.
fn brace_may_be(word: &str, name: &str) -> bool {
    let Some(open) = word.find('{') else {
        return false;
    };
    let Some(close) = word[open..].find('}').map(|at| open + at) else {
        return false;
    };
    let (prefix, inner, suffix) = (&word[..open], &word[open + 1..close], &word[close + 1..]);
    inner
        .split(',')
        .any(|alt| basename(&format!("{prefix}{alt}{suffix}")) == name)
}

/// Each run of whitespace becomes one space, or one newline when the run contains a newline, so a
/// power command on its own line stays anchored to the line break before it. Leading and trailing
/// runs are dropped.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run: Option<bool> = None;
    for c in text.chars() {
        if c.is_whitespace() {
            *run.get_or_insert(false) |= c == '\n';
        } else {
            if let Some(newline) = run.take()
                && !out.is_empty()
            {
                out.push(if newline { '\n' } else { ' ' });
            }
            out.push(c);
        }
    }
    out
}

/// The deny file's text, or `None` when there is no file. Any other read failure is an error that
/// names the file.
fn read_deny_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("reading deny file {}: {error}", path.display())),
    }
}

/// The text a pattern is matched against: the `bash` command, or the `write`/`edit` path.
fn command_text<'a>(tool_name: &str, args: &'a Value) -> Option<&'a str> {
    let key = match tool_name {
        "bash" => "command",
        "write" | "edit" => "path",
        _ => return None,
    };
    args.get(key)?.as_str()
}

/// Lexical cwd-escape pre-check for the write path. A relative path escapes when `..` pops above
/// the root. Returns the stable Ask reason `path escapes cwd: {p}`.
pub fn escape_ask_reason(tool_name: &str, args: &Value) -> Option<String> {
    if tool_name != "write" {
        return None;
    }
    let path = args.get("path")?.as_str()?;
    if path_escapes_lexically(path) {
        Some(format!("path escapes cwd: {path}"))
    } else {
        None
    }
}

fn path_escapes_lexically(path: &str) -> bool {
    let parsed = Path::new(path);
    if parsed.is_absolute() {
        return false;
    }
    let mut depth = 0i32;
    for comp in parsed.components() {
        match comp {
            std::path::Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            std::path::Component::Normal(_) => depth += 1,
            _ => {}
        }
    }
    false
}

/// Gate one tool call against the policy. `_tool_use_id` is accepted for signature parity with
/// the bus-era gate. Nothing in this module reads it. `cwd` is the directory a relative delete
/// target resolves against.
pub fn gate_in_path_with_tool_use_id(
    policy: &DenyPolicy,
    tool_name: &str,
    args: &Value,
    cwd: &Path,
    _tool_use_id: Option<&str>,
) -> GateDecision {
    gate_one_path(policy, tool_name, args, cwd)
}

/// Gates one call whose path, if any, is the `path` argument (or the `bash` command).
fn gate_one_path(policy: &DenyPolicy, tool_name: &str, args: &Value, cwd: &Path) -> GateDecision {
    let places = Places::new(args, cwd);
    if let Some(reason) = policy.deny_hit_at(tool_name, args, &places) {
        return GateDecision::Deny { reason };
    } else if let Some(reason) = project::protected_refusal(policy, tool_name, args, &places) {
        return GateDecision::Deny { reason };
    } else if let Some(reason) = hidden_write_reason(policy, tool_name, args) {
        return GateDecision::Deny { reason };
    } else if let Some(reason) = policy.python_ask_reason(tool_name, args, &places) {
        return GateDecision::Ask {
            args: args.clone(),
            reason,
        };
    }
    if let Some(reason) = escape_ask_reason(tool_name, args) {
        return GateDecision::Ask {
            args: args.clone(),
            reason,
        };
    }
    if let Some(reason) = policy.ask_hit(tool_name, args) {
        return GateDecision::Ask {
            args: args.clone(),
            reason,
        };
    }
    GateDecision::Allow { args: args.clone() }
}

/// The no-write refusal (the line [`DenyPolicy`]'s refuse rules give) for a read-only seat's `bash` command
/// that writes where no refuse rule sees it: a sqlite3 dot command, or a substitution in the value of an
/// integer variable, which bash evaluates as arithmetic even when the value is single-quoted.
fn hidden_write_reason(policy: &DenyPolicy, tool_name: &str, args: &Value) -> Option<String> {
    if policy.seat_writes != SeatWrites::None || tool_name != "bash" {
        return None;
    }
    let text = command_text(tool_name, args)?;
    let parsed = parse_commands(text, &call_lookup(args), &policy.wrappers)?;
    let mut integers = BTreeSet::new();
    parsed
        .all()
        .into_iter()
        .filter(|simple| !simple.stored)
        .any(|simple| {
            sqlite_writes(&simple.words, &policy.wrappers)
                || integer_runs_substitution(simple, &mut integers)
        })
        .then(|| {
            "blocked by deny policy: this seat has no write; return the findings in your report."
                .to_owned()
        })
}

/// Whether a simple command runs sqlite3, itself or behind a wrapper, with an argument (a `-cmd` value
/// included) that is a dot command running a shell or redirecting output to a file. sqlite3 takes a prefix
/// of a dot command's name.
fn sqlite_writes(words: &[String], wrappers: &[String]) -> bool {
    let Some(program) = program_index(words) else {
        return false;
    };
    let wrapped = wrappers
        .iter()
        .any(|wrapper| wrapper == basename(&words[program]));
    let Some(at) = (program..words.len())
        .take(if wrapped { words.len() } else { 1 })
        .find(|&at| basename(&words[at]) == "sqlite3")
    else {
        return false;
    };
    words[at + 1..].iter().any(|arg| {
        let Some(command) = arg.strip_prefix('.') else {
            return false;
        };
        let mut parts = command.split_whitespace();
        let name = parts.next().unwrap_or_default().trim_matches(['"', '\'']);
        let names = |full: &str| name.len() >= 2 && full.starts_with(name);
        if name == "o" || names("output") {
            // With no file, or `stdout`, the output stays where it is.
            return parts.next().is_some_and(|file| file != "stdout");
        }
        names("shell") || names("system") || names("once")
    })
}

/// Whether a simple command gives an integer variable a value holding a substitution. `integers` collects
/// the names a `declare -i` (or a builtin of its family) has named, so a later assignment to one counts too.
fn integer_runs_substitution(simple: &Simple, integers: &mut BTreeSet<String>) -> bool {
    // A leading `NAME=value` leaves the words; its value was read as a stored command.
    if simple.sets.iter().any(|name| integers.contains(name))
        && simple
            .subs
            .iter()
            .flatten()
            .any(|value| value.stored && !value.subs.is_empty())
    {
        return true;
    }
    let Some(at) = program_index(&simple.words) else {
        return false;
    };
    if !matches!(
        simple.words[at].as_str(),
        "declare" | "typeset" | "local" | "export" | "readonly"
    ) {
        return false;
    }
    let args = &simple.words[at + 1..];
    let integer = args
        .iter()
        .any(|arg| short_flags(arg).is_some_and(|flags| flags.contains('i')));
    args.iter().filter(|arg| !arg.starts_with('-')).any(|arg| {
        let name = assigned_name(arg);
        if integer {
            integers.insert(name.to_owned());
        }
        integers.contains(name)
            && arg
                .split_once('=')
                .is_some_and(|(_, value)| value.contains("$(") || value.contains('`'))
    })
}

/// What a `PermissionRequestHook` decides for one held call.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionEffect {
    /// Proceed, with these args.
    Allow { args: Value },
    /// Refuse with this message.
    Deny { message: String },
    /// Defer to the human approval path.
    Ask,
}

/// An installed hook that may decide an Ask before a human is asked.
pub trait PermissionRequestHook: Send + Sync {
    fn request<'a>(
        &'a self,
        tool_name: &'a str,
        args: &'a Value,
    ) -> BoxFuture<'a, PermissionEffect>;
}

/// What the chat is told while a call waits: one numbered row, no reply channel.
/// The chat answers through the approval journal, which the gate polls on a timer.
/// A daemon chat with no client attached gets its notices answered by the daemon's `watch_approvals`
/// (frank-daemon `registry::adopt`) with `pending_approval::resolve_unattended`: a held call with
/// nobody to answer it would otherwise never get a result.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalNotice {
    pub tool_call_id: String,
    pub ticket_id: String,
    pub number: usize,
    pub tool_name: String,
    pub args: String,
    pub reason: String,
    pub cwd: Option<String>,
    pub requester: Option<String>,
}

pub type ApprovalSender = tokio::sync::mpsc::UnboundedSender<ApprovalNotice>;

/// The tier `write` mode reads; only tier 2 asks. `history_search` with `all_roles` is 2, since it returns every
/// transcript text, not only the user's own messages.
fn approval_tier(tool: &str, args: &Value) -> u8 {
    match tool {
        "history_search" if args.get("all_roles").and_then(Value::as_bool) == Some(true) => 2,
        "read" | "grep" | "find" | "ls" | "ast_grep" | "ast_block" | "history_search"
        | "webfetch" | "web_search" | "computer_snapshot" | "todo" | "load_tools" | "ask"
        | "yield" => 0,
        "write" | "edit" | "ast_rewrite" => 1,
        _ if tool.starts_with("mcp__") => 1,
        _ => 2,
    }
}

pub struct ProjectRules {
    /// The folders the project covers. A write inside one runs with no question. Absolute.
    pub roots: Vec<PathBuf>,
    /// The folders a scoped seat's `write(glob)` allows (`tools.writeScopeRoots`), which the sandbox confines its
    /// `write` and `edit` calls to. A write inside one runs with no question, like a write inside the project.
    pub seat_roots: Vec<PathBuf>,
    /// The name of the helper tool. Its calls are judged by their items, and a call with no `tasks` runs.
    pub task: &'static str,
    /// Whether two paths are checkouts of one git repository: a `task` item's `repo` that is one of the chat's own
    /// checkouts runs with no question.
    pub same_repository: fn(&Path, &Path) -> bool,
    /// Whether `bash` and `eval` run in the OS box, so an approved call that leaves the project runs without it.
    pub boxed: bool,
    /// Whether this session is a result check's box. Its gate asks nothing for a call the gate would hold (step 1):
    /// a `Deny` still refuses. The main agent never has this set.
    pub result_check: bool,
    /// Tools that run with no question besides the built-in list: the extension tools the box holds.
    pub free_tools: BTreeSet<String>,
    /// A delete of more files than this asks first.
    pub many_deletes: usize,
    /// Called with the call id of an approved call that leaves the project, just before it runs.
    pub release: Arc<dyn Fn(&str) + Send + Sync>,
    /// Whether a `bash` call's grant key is covered by a yes the chat already gave.
    pub granted: Arc<dyn Fn(&GrantKey) -> bool + Send + Sync>,
    /// Records that a `bash` call's grant key is covered for the rest of the chat.
    pub remember_grant: Arc<dyn Fn(GrantKey) + Send + Sync>,
    /// The page a `browser_session` call acts on: its address, when the call names one this gate can read.
    pub page_url: Arc<dyn Fn(&Value) -> Option<String> + Send + Sync>,
}

/// What a `bash` yes covers: the command as typed, the folder it runs in and the call's environment.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GrantKey {
    pub command: String,
    pub cwd: String,
    pub env: Vec<(String, String)>,
}

/// The grants a chat's yes has recorded. Shared by the gate and the chat's state, so a grant lasts for the chat.
#[derive(Clone, Default)]
pub struct Grants(Arc<Mutex<BTreeSet<GrantKey>>>);

impl Grants {
    pub fn contains(&self, key: &GrantKey) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(key)
    }

    pub fn insert(&self, key: GrantKey) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key);
    }
}

/// The grant key of a `bash` call: its command as typed, the folder it runs in (resolved as [`bash_cwd`] resolves it,
/// the raw `cwd` when that cannot resolve), and its call environment. `None` when the call has no readable command.
fn grant_key(args: &Value, session_cwd: &Path) -> Option<GrantKey> {
    let command = command_text("bash", args)?.to_owned();
    let cwd = match args.get("cwd").and_then(Value::as_str) {
        Some(dir) => bash_cwd(dir, session_cwd).map_or_else(|| dir.to_owned(), |path| path.display().to_string()),
        None => physical(session_cwd)
            .unwrap_or_else(|| session_cwd.to_path_buf())
            .display()
            .to_string(),
    };
    let mut env: Vec<(String, String)> = args
        .get("env")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(name, value)| {
                    (name.clone(), value.as_str().map_or_else(|| value.to_string(), str::to_owned))
                })
                .collect()
        })
        .unwrap_or_default();
    env.sort();
    Some(GrantKey { command, cwd, env })
}

/// Whether a `bash` call is covered by a yes the chat already gave. A call with no readable command is never covered.
fn granted_command(project: &ProjectRules, args: &Value, session_cwd: &Path) -> bool {
    grant_key(args, session_cwd).is_some_and(|key| (project.granted)(&key))
}

/// The owning chat's approval journal a helper lane's held calls write to, so the chat asks and the
/// helper waits there. `requester` names the helper in the ticket's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedApprovals {
    pub dir: PathBuf,
    pub session: String,
    pub requester: String,
}

pub struct GateConfig {
    pub policy: DenyPolicy,
    pub approval_mode: ApprovalMode,
    pub approval: BTreeMap<String, ApprovalPolicy>,
    /// The `project` approval mode's rules. Read only in that mode.
    pub project: ProjectRules,
    /// Relative to `cwd`. An absolute path replaces `cwd`.
    pub store_dir: PathBuf,
    pub cwd: PathBuf,
    pub session_id: String,
    pub asker: Option<ApprovalSender>,
    /// The owning chat's journal and session, for a helper lane. `None` keeps the journal under `cwd`.
    pub shared: Option<SharedApprovals>,
    pub permission: Option<Arc<dyn PermissionRequestHook>>,
    /// The session's secrets. A held call's journal entry and notice hold its arguments with each
    /// secret value replaced by its placeholder. `None` leaves the arguments as they are.
    pub secrets: Option<Arc<Secrets>>,
    /// How often a held call re-reads the journal for a verdict another process recorded.
    pub journal_poll: std::time::Duration,
}

/// Tools that touch only the session and never the machine, the network or another session. Always-ask
/// holds every other tool call, and lets these run, so a turn can finish and `ask` or `yield` can answer.
const SESSION_ONLY_TOOLS: &[&str] = &["todo", "ask", "yield", "load_tools"];

/// What [`SafetyGate::decide`] reads, shared with the blocking thread that runs it.
struct Rules {
    policy: DenyPolicy,
    approval_mode: ApprovalMode,
    approval: BTreeMap<String, ApprovalPolicy>,
    cwd: PathBuf,
    project: ProjectRules,
}

/// One call's decision, and whether an approval of its ask leaves the project folder, so the box is released for it.
struct Judged {
    decision: GateDecision,
    leaves: bool,
    /// Whether the project's held reasons include a `leaveProject` or network hold, which a yes covers for the chat.
    grantable: bool,
}

impl Rules {
    fn decide(&self, tool_name: &str, args: &Value) -> GateDecision {
        self.judge(tool_name, args).decision
    }

    fn judge(&self, tool_name: &str, args: &Value) -> Judged {
        let decision =
            gate_in_path_with_tool_use_id(&self.policy, tool_name, args, &self.cwd, None);
        let decision = match decision {
            GateDecision::Ask { args, .. } if self.project.result_check => GateDecision::Allow { args },
            decision => decision,
        };
        if matches!(decision, GateDecision::Deny { .. }) {
            return Judged {
                decision,
                leaves: false,
                grantable: false,
            };
        }
        let policy = self.approval.get(tool_name);
        if policy == Some(&ApprovalPolicy::Deny) {
            return Judged {
                decision: GateDecision::Deny {
                    reason: format!("tool denied by approval policy: {tool_name}"),
                },
                leaves: false,
                grantable: false,
            };
        }
        // `project` and `always-ask` hold the call unless a per-tool policy allows it outright, so an approved
        // call that leaves the project is released from the box.
        let held = (matches!(self.approval_mode, ApprovalMode::Project | ApprovalMode::AlwaysAsk)
            && policy != Some(&ApprovalPolicy::Allow))
        .then(|| {
            project::project_held(
                &self.policy,
                &self.project,
                tool_name,
                args,
                &self.cwd,
                self.approval_mode == ApprovalMode::Project,
            )
        })
        .flatten();
        let gate_reason = match &decision {
            GateDecision::Ask { reason, .. } => Some(reason.clone()),
            _ => None,
        };
        // A deny-file or other gate ask keeps its reason. A call the project also holds carries both reasons, and
        // leaves only when the project says it does.
        if let Some(gate_reason) = gate_reason {
            return match held {
                Some(held) => {
                    let mut reasons = vec![gate_reason];
                    add_reasons(&mut reasons, held.reasons);
                    Judged {
                        decision: ask(args, &reasons),
                        leaves: held.leaves,
                        grantable: held.grantable,
                    }
                }
                None => Judged {
                    decision,
                    leaves: false,
                    grantable: false,
                },
            };
        }
        let prompt = match policy {
            Some(ApprovalPolicy::Allow) => false,
            Some(ApprovalPolicy::Prompt) => true,
            Some(ApprovalPolicy::Deny) => unreachable!(),
            None => match self.approval_mode {
                ApprovalMode::AlwaysAsk => !SESSION_ONLY_TOOLS.contains(&tool_name),
                ApprovalMode::Write => approval_tier(tool_name, args) > 1,
                ApprovalMode::Project | ApprovalMode::Yolo => false,
            },
        };
        let mut reasons = Vec::new();
        let (leaves, grantable) = match held {
            Some(held) => {
                add_reasons(&mut reasons, held.reasons);
                (held.leaves, held.grantable)
            }
            None => (false, false),
        };
        // The project's reason says why the call is held, so the generic one is added only without it.
        if prompt && reasons.is_empty() {
            reasons.push(format!("approval required for {tool_name}"));
        }
        if reasons.is_empty() {
            return Judged {
                decision,
                leaves: false,
                grantable: false,
            };
        }
        Judged {
            decision: ask(args, &reasons),
            leaves,
            grantable,
        }
    }
}

/// Adds each of `more` that `reasons` does not hold yet.
fn add_reasons(reasons: &mut Vec<String>, more: Vec<String>) {
    for reason in more {
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
}

/// The ask decision for a call that needs approval, its reasons joined by `; `.
fn ask(args: &Value, reasons: &[String]) -> GateDecision {
    GateDecision::Ask {
        args: args.clone(),
        reason: reasons.join("; "),
    }
}

/// The gate in front of every tool call. It is the `CallHooks` for a session.
pub struct SafetyGate {
    rules: Arc<Rules>,
    store: Mutex<TicketStore>,
    session_id: String,
    /// The session a ticket is requested under: the owning chat's for a helper lane, else `session_id`.
    ticket_session: String,
    /// The helper's name, prefixed to a ticket's reason. Set only for a helper lane.
    requester: Option<String>,
    asker: Option<ApprovalSender>,
    permission: Option<Arc<dyn PermissionRequestHook>>,
    secrets: Option<Arc<Secrets>>,
    journal_poll: std::time::Duration,
    next_number: AtomicUsize,
}

impl SafetyGate {
    pub fn new(config: GateConfig) -> Result<Self, String> {
        let (store_dir, ticket_session, requester) = match config.shared {
            Some(shared) => (shared.dir, shared.session, Some(shared.requester)),
            None => (config.cwd.join(&config.store_dir), config.session_id.clone(), None),
        };
        let store = TicketStore::open(&store_dir)?;
        Ok(Self {
            rules: Arc::new(Rules {
                policy: config.policy,
                approval_mode: config.approval_mode,
                approval: config.approval,
                cwd: config.cwd,
                project: config.project,
            }),
            store: Mutex::new(store),
            session_id: config.session_id,
            ticket_session,
            requester,
            asker: config.asker,
            permission: config.permission,
            secrets: config.secrets,
            journal_poll: config.journal_poll,
            next_number: AtomicUsize::new(1),
        })
    }

    /// The gate's decision for one call, before any approval.
    pub fn decide(&self, tool_name: &str, args: &Value) -> GateDecision {
        self.rules.decide(tool_name, args)
    }

    /// `denied: approval denied: ticket {id}: tool {tool} denied by approver`.
    pub fn denied_text(ticket_id: &str, tool_name: &str) -> String {
        format!("denied: approval denied: ticket {ticket_id}: tool {tool_name} denied by approver")
    }

    /// `approval cancelled: ticket {id}: tool {tool} cancelled with the run`.
    pub fn cancelled_text(ticket_id: &str, tool_name: &str) -> String {
        format!("approval cancelled: ticket {ticket_id}: tool {tool_name} cancelled with the run")
    }

    pub fn unattended_text(ticket_id: &str, tool_name: &str) -> String {
        format!(
            "approval not answered: ticket {ticket_id}: no client was attached to ask for tool {tool_name}, so it did not run and nobody denied it"
        )
    }

    /// The arguments the journal and the notice hold: each secret value replaced by its placeholder.
    /// The call itself still runs with the restored arguments.
    fn shown_args(&self, args: &Value) -> Value {
        let Some(secrets) = &self.secrets else {
            return args.clone();
        };
        // `obfuscate_output` masks every string in the details value; there is no text block.
        let mut shown = Some(args.clone());
        secrets.obfuscate_output(&mut [], &mut shown);
        shown.unwrap_or_default()
    }

    /// The reason the journal and the notice hold, with each secret value replaced by its placeholder.
    /// An ask reason can carry call text, such as the path a write escapes the cwd with.
    fn shown_reason(&self, reason: &str) -> String {
        match &self.secrets {
            None => reason.to_owned(),
            Some(secrets) => secrets.obfuscate(reason),
        }
    }

    /// A shared journal routes to the owning chat, but verdicts belong to the executing helper.
    fn helper_session(&self) -> Option<&str> {
        self.requester.as_ref().map(|_| self.session_id.as_str())
    }

    fn lock_store(&self) -> MutexGuard<'_, TicketStore> {
        self.store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn before_call(&self, call: &ToolCall, cancel: &CancellationToken) -> HookVerdict {
        let args = Value::Object(call.arguments.clone());
        // The rules walk the disk, so they run off the async workers. The verdict is awaited here, so the
        // tool cannot start before it.
        let rules = Arc::clone(&self.rules);
        let name = call.name.clone();
        let checked = tokio::task::spawn_blocking(move || (rules.judge(&name, &args), args)).await;
        let (judged, args) = match checked {
            Ok(checked) => checked,
            Err(error) => return block(format!("safety gate check did not finish: {error}")),
        };
        let reason = match judged.decision {
            GateDecision::Allow { .. } => {
                // A command the chat's yes covers runs unboxed, so a network call it makes goes out.
                if self.rules.approval_mode == ApprovalMode::Project
                    && call.name == "bash"
                    && granted_command(&self.rules.project, &args, &self.rules.cwd)
                {
                    (self.rules.project.release)(call.id.as_str());
                }
                return HookVerdict::Pass;
            }
            GateDecision::Deny { reason } => return block(reason),
            GateDecision::Ask { reason, .. } => reason,
        };
        // In `project` and `always-ask` mode a yes is for one call: a second identical call asks again.
        let once = matches!(self.rules.approval_mode, ApprovalMode::Project | ApprovalMode::AlwaysAsk)
            .then(|| self.shown_args(&args));
        // A `bash` yes for a network or `leaveProject` hold covers its command, folder and environment for the rest of
        // the chat in `project` mode. `always-ask` records no chat grant, so every identical call asks again.
        let remembered = if self.rules.approval_mode == ApprovalMode::Project && judged.grantable && call.name == "bash" {
            grant_key(&args, &self.rules.cwd)
        } else {
            None
        };
        let verdict = self.approve(call, args, reason, cancel).await;
        if !matches!(verdict, HookVerdict::Pass) {
            return verdict;
        }
        if let Some(shown) = once
            && let Err(error) = self.lock_store().spend(&call.name, &shown, self.helper_session())
        {
            return block(format!("approval ticket not recorded: {error}"));
        }
        // An approved call that leaves the project runs without the OS box: the release names it before it runs.
        if judged.leaves {
            (self.rules.project.release)(call.id.as_str());
        }
        if let Some(key) = remembered {
            (self.rules.project.remember_grant)(key);
        }
        verdict
    }

    /// Asks for a held call: the permission hook, then the journal and the chat.
    async fn approve(
        &self,
        call: &ToolCall,
        args: Value,
        reason: String,
        cancel: &CancellationToken,
    ) -> HookVerdict {
        let args = match &self.permission {
            None => args,
            Some(permission) => match permission.request(&call.name, &args).await {
                PermissionEffect::Deny { message } => return block(format!("denied: {message}")),
                PermissionEffect::Allow { args: updated } => {
                    if updated == args {
                        return HookVerdict::Pass;
                    }
                    return match updated {
                        Value::Object(map) => HookVerdict::Rewrite(map),
                        _ => block("permission hook returned non-object args"),
                    };
                }
                PermissionEffect::Ask => args,
            },
        };
        let shown = self.shown_args(&args);
        let shown_reason = self.shown_reason(&reason);
        let shown_reason = match &self.requester {
            Some(name) => format!("helper {name}: {shown_reason}"),
            None => shown_reason,
        };
        let ticket = self.lock_store().request(
            &call.name,
            &shown,
            Some(&shown_reason),
            Some(self.ticket_session.as_str()),
            self.helper_session(),
            Some(&self.shown_reason(&self.rules.cwd.display().to_string())),
            self.requester.as_deref(),
            self.asker.is_some(),
        );
        let ticket = match ticket {
            Ok(ticket) => ticket,
            Err(error) => return block(format!("approval ticket not recorded: {error}")),
        };
        match ticket.status {
            TicketStatus::Approved => HookVerdict::Pass,
            TicketStatus::Denied => block(Self::denied_text(&ticket.id, &call.name)),
            TicketStatus::Released => block(format!(
                "approval released: ticket {}: no verdict",
                ticket.id
            )),
            TicketStatus::Pending => match (&self.asker, &self.requester) {
                (None, None) => block(format!(
                    "approval required: ticket {}: {shown_reason}",
                    ticket.id
                )),
                // A yolo helper has no chat to answer: refuse now, as the unattended path does.
                (None, Some(_)) if self.rules.approval_mode == ApprovalMode::Yolo => {
                    self.refuse_unattended(&ticket, call)
                }
                (asker, _) => {
                    self.await_verdict(
                        call,
                        &shown,
                        &ticket,
                        &shown_reason,
                        asker.as_ref(),
                        cancel,
                    )
                    .await
                }
            },
        }
    }

    /// Refuses a held call that no client can answer. The ticket ends released with no verdict: it is no
    /// longer pending, and a later attended call of the same tool and args asks again.
    fn refuse_unattended(&self, ticket: &Ticket, call: &ToolCall) -> HookVerdict {
        let _ = self.lock_store().release(
            &ticket.id,
            &self.ticket_session,
            TicketSource::Unavailable,
            Some(&self.session_id),
        );
        block(Self::unattended_text(&ticket.id, &call.name))
    }

    /// Holds the call until the chat answers its call id, another process records a verdict on
    /// its ticket, or the run is cancelled, then acts on the first verdict the journal holds.
    async fn await_verdict(
        &self,
        call: &ToolCall,
        args: &Value,
        ticket: &Ticket,
        reason: &str,
        asker: Option<&ApprovalSender>,
        cancel: &CancellationToken,
    ) -> HookVerdict {
        // The caller may race this wait against the run's cancel and drop it before the cancel arm below
        // runs. Then the ticket is released here, as cancelled; a ticket already settled is left as it is.
        let _release = CancelledRelease {
            gate: self,
            ticket_id: ticket.id.clone(),
            cancel: cancel.clone(),
        };
        // Registered before the notice goes out, so a fast answer cannot miss the waiter.
        let mut verdict = pending_approval::insert(&self.session_id, &call.id);
        let notice = ApprovalNotice {
            tool_call_id: call.id.clone(),
            ticket_id: ticket.id.clone(),
            number: self.next_number.fetch_add(1, Ordering::Relaxed),
            tool_name: call.name.clone(),
            args: args.to_string(),
            reason: reason.to_owned(),
            cwd: ticket.cwd.clone(),
            requester: ticket.requester.clone(),
        };
        // A helper lane has no asker: its ticket waits in the owning chat's journal alone.
        if let Some(asker) = asker
            && asker.send(notice).is_err()
        {
            return block(format!("approval required: ticket {}: {reason}", ticket.id));
        }
        // The first verdict on the ticket counts, whichever process recorded it: a shell
        // `frank approvals resolve` ends the wait, and a key press that arrives after it is refused.
        // The run's own cancel ends it too, with nobody answering.
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    // A hold nobody is waiting on is not left pending for the next identical call.
                    let _ = self.lock_store().release(
                        &ticket.id,
                        &self.ticket_session,
                        TicketSource::Cancelled,
                        Some(&self.session_id),
                    );
                    return block(Self::cancelled_text(&ticket.id, &call.name));
                }
                polled = tokio::time::timeout(self.journal_poll, &mut verdict) => match polled {
                    // Nobody decided, so the call is refused and its ticket released.
                    Ok(Ok(Verdict::Unattended)) => {
                        return self.refuse_unattended(ticket, call);
                    }
                    Ok(Ok(Verdict::Answer(approved))) => {
                        let _ = self.lock_store().resolve_with_source(
                            &ticket.id,
                            approved,
                            TicketSource::User,
                            Some(&self.session_id),
                            None,
                        );
                        break;
                    }
                    // The sender was dropped: a later call with the same call id replaced this waiter in the
                    // pending registry. Nobody answered this ticket, so it is not resolved and stays pending.
                    Ok(Err(_)) => break,
                    Err(_) => {
                        if !matches!(
                            self.lock_store().status(&ticket.id),
                            Ok(TicketStatus::Pending)
                        ) {
                            break;
                        }
                    }
                },
            }
        }
        let settled = self.lock_store().status(&ticket.id);
        match settled {
            Ok(TicketStatus::Approved) => HookVerdict::Pass,
            Ok(TicketStatus::Denied) => block(Self::denied_text(&ticket.id, &call.name)),
            // Only a dropped waiter leaves the ticket pending here: it is recorded and still waits for an answer.
            Ok(TicketStatus::Pending) => {
                block(format!("approval awaiting an answer: ticket {}", ticket.id))
            }
            Ok(TicketStatus::Released) => block(format!(
                "approval released: ticket {}: no verdict",
                ticket.id
            )),
            Err(error) => block(format!("approval ticket not recorded: {error}")),
        }
    }
}

/// Releases a parked ticket as cancelled when its wait is dropped after the run was cancelled.
struct CancelledRelease<'a> {
    gate: &'a SafetyGate,
    ticket_id: String,
    cancel: CancellationToken,
}

impl Drop for CancelledRelease<'_> {
    fn drop(&mut self) {
        if self.cancel.is_cancelled() {
            let _ = self.gate.lock_store().release(
                &self.ticket_id,
                &self.gate.ticket_session,
                TicketSource::Cancelled,
                Some(&self.gate.session_id),
            );
        }
    }
}

fn block(text: impl Into<String>) -> HookVerdict {
    HookVerdict::Block(Arc::from(text.into()))
}

impl CallHooks for SafetyGate {
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        _parent: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(self.before_call(call, cancel))
    }

    fn after<'a>(
        &'a self,
        _call: &'a ToolCall,
        _parent: Option<&'a str>,
        _result: &'a AgentToolResult,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async { AfterVerdict::Pass })
    }
}
