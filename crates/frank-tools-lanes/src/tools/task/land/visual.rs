//! A verifier PASS on a head that changes a rendered surface counts only when the verifier looked at
//! a picture. The rendered surfaces are the `covers:` paths of the installed skills whose front
//! matter `kind:` is `visual` or `animation`; with none installed nothing here refuses. A skill or a setting that
//! cannot be read refuses the PASS, since it may name such a path.
//!
//! A head that changes a path in a skill's `check_covers:` also needs the verifier's last run of that skill's
//! `check_command:` to have exited 0, read from the recorded tool call and result, never from the report.
//!
//! Source: none (new code)

use std::collections::BTreeSet;
use std::iter::Peekable;
use std::path::Path;
use std::str::Chars;

use frank_archive::child_ledger::ChildEntry;
use frank_loader::playbook_header::Gate;

use super::brief_check;
use super::brief_check::skill_fronts::{ScreenCheck, covered, screen_checks, visual_skills};

/// The refusal for `child`'s PASS on the head `sha`, or `Ok` when it counts: it passes both the picture rule and
/// the screen check rule. A PASS no gate requires is never refused: the head clears without it.
pub(super) fn check(
    child: &ChildEntry,
    gate: Gate,
    cwd: &Path,
    sha: &str,
    trunk: &str,
) -> Result<(), String> {
    if gate != Gate::Required {
        return Ok(());
    }
    // Before the picture: the screen check rule reads the same skills, so a picture does not excuse a failed load.
    let skills = visual_skills(cwd).map_err(|error| {
        let sha8 = sha.get(..8).unwrap_or(sha);
        let lane = child.lane.as_deref().unwrap_or(&child.id);
        format!(
            "verifier {lane} PASS on {sha8} does not count: the installed skills cannot be read, so the paths that need a picture are unknown; repair what this names: {error:#}"
        )
    })?;
    picture(child, cwd, sha, trunk, &skills)?;
    screens(child, cwd, sha, trunk)
}

/// The picture rule. The PASS counts when the verifier was launched with `surface: visual` and its report names an
/// existing image file, or when the head changes no covered path.
fn picture(
    child: &ChildEntry,
    cwd: &Path,
    sha: &str,
    trunk: &str,
    skills: &[(String, Vec<String>)],
) -> Result<(), String> {
    if skills.is_empty() || saw_a_picture(child, cwd) {
        return Ok(());
    }
    let sha8 = sha.get(..8).unwrap_or(sha);
    let lane = child.lane.as_deref().unwrap_or(&child.id);
    let Some(changed) = changed_files(cwd, sha, trunk) else {
        return Err(format!(
            "verifier {lane} PASS on {sha8} does not count: the files the head changes from {trunk} cannot be listed; fetch {trunk}, or launch a verifier with `surface: visual` whose report names an existing captured image file"
        ));
    };
    match skills
        .iter()
        .find(|(_, covers)| changed.iter().any(|path| covered(path, covers)))
    {
        Some((name, _)) => Err(format!(
            "verifier {lane} PASS on {sha8} does not count: the head changes a path the visual skill `{name}` covers; launch a verifier with `surface: visual` whose report names an existing captured image file"
        )),
        None => Ok(()),
    }
}

/// The screen check rule. The PASS counts when no changed path is in a `check_covers:` whose script the head holds,
/// or when the last run of that check the verifier's transcript records as finished ran it in full and exited 0.
/// Only runs finished since `child.started` count: the child ledger's newest start, written when the verifier got its
/// first brief and again at each revive. The transcript records a revive only as one more user message, as it does a
/// nudge the harness sends, so it cannot place one.
///
/// Not proved: which commit the `--bin` binary was built from, which checkout the run was in, and that a message
/// steered into a lane the daemon still held (it writes no start) did not move the verifier to another head. A
/// revive the daemon did itself is written when the parent first follows it, so it can refuse a run made before that.
fn screens(child: &ChildEntry, cwd: &Path, sha: &str, trunk: &str) -> Result<(), String> {
    let checks = screen_checks(cwd);
    if checks.is_empty() {
        return Ok(());
    }
    let sha8 = sha.get(..8).unwrap_or(sha);
    let lane = child.lane.as_deref().unwrap_or(&child.id);
    let Some(changed) = changed_files(cwd, sha, trunk) else {
        return Err(format!(
            "verifier {lane} PASS on {sha8} does not count: the files the head changes from {trunk} cannot be listed; fetch {trunk}"
        ));
    };
    let runs = child
        .transcript
        .as_deref()
        .map_or_else(Vec::new, frank_session::session::lane_report::verifier_bash_runs);
    let in_head = |script: &str| brief_check::git(cwd, &["cat-file", "-e", &format!("{sha}:{script}")]).is_some();
    match unrun(&changed, &checks, in_head, &runs, child.started) {
        Some(check) => Err(refusal(lane, sha8, check)),
        None => Ok(()),
    }
}

/// The refusal for a PASS whose screen check run does not count, naming one command that does.
fn refusal(lane: &str, sha8: &str, check: &ScreenCheck) -> String {
    let ScreenCheck { skill, command, .. } = check;
    let bin = if split_bin(command.split_whitespace()).1.is_empty() {
        " --bin target/debug/frank"
    } else {
        ""
    };
    format!(
        "verifier {lane} PASS on {sha8} does not count: the head changes a path the `{skill}` skill's `check_covers:` lists, and the verifier's transcript does not show its last run of that check, since it was last given its work, exiting 0; revive or launch a verifier that runs the check as its own bash call, `{command}{bin}` exiting 0 on a build of the head, with only `cd DIR &&` before it and nothing after it"
    )
}

/// The first check that covers a `changed` path, has its script in the head, and whose last run in `runs` finished
/// at or after `since` does not count.
fn unrun<'a>(
    changed: &[String],
    checks: &'a [ScreenCheck],
    in_head: impl Fn(&str) -> bool,
    runs: &[(String, i64, u64)],
    since: u64,
) -> Option<&'a ScreenCheck> {
    checks.iter().find(|check| {
        let (words, _) = split_bin(check.command.split_whitespace());
        let Some(script) = words.iter().position(|word| word.contains('/') && in_head(word)) else {
            return false;
        };
        changed.iter().any(|path| covered(path, &check.covers))
            && !runs
                .iter()
                .rev()
                .find(|(command, _, at)| *at >= since && runs_check(command, &words, script))
                .is_some_and(|(command, code, _)| *code == 0 && judges(command, &words, script))
    })
}

/// `words` without their `--bin PATH` and `--bin=PATH`, and the paths those named.
pub(in super::super) fn split_bin<'a>(mut words: impl Iterator<Item = &'a str>) -> (Vec<&'a str>, Vec<&'a str>) {
    let (mut rest, mut bins) = (Vec::new(), Vec::new());
    while let Some(word) = words.next() {
        if word == "--bin" {
            bins.push(words.next().unwrap_or_default());
        } else if let Some(path) = word.strip_prefix("--bin=") {
            bins.push(path);
        } else {
            rest.push(word);
        }
    }
    (rest, bins)
}

/// Programs that only search or print what their arguments name, so a step they head runs none of it.
const SEARCH_OR_PRINT: &[&str] = &[
    "grep", "egrep", "fgrep", "rg", "ag", "git", "echo", "printf", "cat", "head", "tail", "sed", "awk", "ls", "wc",
    "less",
];
/// Shell keywords that stand before a step's program.
const KEYWORDS: &[&str] = &["if", "then", "elif", "else", "while", "until", "do", "!", "{"];
/// Characters that end an unquoted word.
const SEPARATORS: &[char] = &[' ', '\t', '\n', ';', '|', '&', '(', ')', '`', '<', '>'];

/// Whether the shell `command` runs the check `words`, whose script is `words[script]`, in any form. Whether that
/// run counts is `judges`.
///
/// Any step that names the script's file, followed by the check's subcommand, is a run, unless its program only
/// searches or prints (`SEARCH_OR_PRINT`) or a later word asks for help. So a run stays a run behind any wrapper,
/// interpreter or runner, in a quoted command string and in a command substitution: it cannot count as green, but
/// it still overrides an earlier green one, as a red, piped or partial run does.
fn runs_check(command: &str, words: &[&str], script: usize) -> bool {
    let shell = shell_steps(command);
    shell.steps.iter().chain(&shell.inner).any(|step| step_runs(step, words, script))
}

/// `runs_check` for one simple command.
fn step_runs(step: &[String], words: &[&str], script: usize) -> bool {
    let Some(at) = program_at(step).filter(|&at| !only_names(&step[at])) else {
        return false;
    };
    let (run, _) = split_bin(step[at..].iter().map(String::as_str));
    let file = Path::new(words[script]).file_name();
    let subcommand = words.get(script + 1);
    run.iter().enumerate().any(|(i, word)| {
        // A word with a separator was quoted or escaped, so it is shorter than its command and may be one itself.
        word.contains(SEPARATORS) && runs_check(word, words, script)
            || Path::new(word).file_name() == file
                && subcommand.is_none_or(|subcommand| run.get(i + 1) == Some(subcommand))
                && !run[i + 1..].iter().any(|arg| matches!(*arg, "--help" | "-h"))
    })
}

/// Where the program of the simple command `step` is, after `NAME=value` prefixes and shell keywords.
fn program_at(step: &[String]) -> Option<usize> {
    step.iter()
        .position(|word| !is_assignment(word) && !KEYWORDS.contains(&word.as_str()))
}

fn only_names(program: &str) -> bool {
    let name = Path::new(program).file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| SEARCH_OR_PRINT.contains(&name))
}

/// Whether exit status 0 of the shell `command` proves that the check `words`, its `check_command:` without `--bin`,
/// ran in full and exited 0: after only `cd DIR &&` steps and variable assignments it runs those words and one
/// `--bin PATH` or `--bin=PATH`, `PATH` holding a `/` so it is not the installed binary found by name. Any other flag
/// (`--help`, `--frame`, `--changed-since`, `--tab`, `--refs`) judges less than the head's screens. The script,
/// `words[script]`, may be named by an absolute path ending in it: which checkout it is in is no more proved than
/// which one `cd DIR` enters.
fn judges(command: &str, words: &[&str], script: usize) -> bool {
    let Some(steps) = and_steps(command) else {
        return false;
    };
    let Some(step) = steps.iter().find(|step| !(step.len() == 2 && step[0] == "cd")) else {
        return false;
    };
    let assignments = step.iter().take_while(|word| is_assignment(word)).count();
    let (rest, bins) = split_bin(step[assignments..].iter().map(String::as_str));
    let same = |(i, (ran, word)): (usize, (&&str, &&str))| {
        ran == word || i == script && Path::new(ran).is_absolute() && Path::new(ran).ends_with(word)
    };
    rest.len() == words.len()
        && rest.iter().zip(words).enumerate().all(same)
        && matches!(bins[..], [path] if path.contains('/'))
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
    })
}

/// A shell command taken apart by `shell_steps`.
struct Shell {
    /// The words of each simple command, quotes removed and redirections dropped.
    steps: Vec<Vec<String>>,
    /// The steps of the command substitutions in double quotes, which read `$()` in their word, and of the
    /// here-document bodies that are not plainly data.
    inner: Vec<Vec<String>>,
    /// Whether only `&&` joins the steps and every quote closes, so that exit status 0 is each step's.
    and_only: bool,
}

/// The words of each `&&` step of `command`, redirections dropped. `None` when the shell's exit status need not be
/// each step's: a pipe, `;`, `||`, `&`, a second line or a subshell, and on an unclosed quote.
fn and_steps(command: &str) -> Option<Vec<Vec<String>>> {
    let shell = shell_steps(command);
    shell.and_only.then_some(shell.steps)
}

fn shell_steps(command: &str) -> Shell {
    scan(&mut command.trim().chars().peekable(), None).0
}

/// A here-document whose body starts after the current line.
struct Heredoc {
    end: String,
    /// `<<-`, which ignores the leading tabs of the closing line.
    tabs: bool,
    /// The delimiter was quoted, so the body expands nothing.
    literal: bool,
    /// The program it is fed to only searches or prints, and no pipe takes it further.
    names_only: bool,
}

/// Reads `chars` up to the unmatched `close` that ends a substitution, or to their end; `true` when `close` was met.
fn scan(chars: &mut Peekable<Chars>, close: Option<char>) -> (Shell, bool) {
    let mut shell = Shell {
        steps: vec![Vec::new()],
        inner: Vec::new(),
        and_only: true,
    };
    let mut word: Option<String> = None;
    // Set after a redirection operator: the next word is its target, not an argument.
    let mut target = false;
    let mut heredocs: Vec<Heredoc> = Vec::new();
    let mut parentheses = 0_usize;
    loop {
        let next = chars.next();
        if next.is_none_or(|c| SEPARATORS.contains(&c)) {
            // Digits right before a redirection name its file descriptor, as in `2>&1`.
            let descriptor = matches!(next, Some('<' | '>'))
                && word.as_deref().is_some_and(|word| word.bytes().all(|b| b.is_ascii_digit()));
            if let Some(done) = word.take()
                && !descriptor
                && !std::mem::take(&mut target)
                && let Some(step) = shell.steps.last_mut()
            {
                step.push(done);
            }
        }
        let Some(c) = next else {
            return (shell, false);
        };
        if close == Some(c) && parentheses == 0 {
            return (shell, true);
        }
        match c {
            ' ' | '\t' => {}
            '&' if chars.next_if_eq(&'&').is_some() => shell.steps.push(Vec::new()),
            '&' if chars.peek() == Some(&'>') => {}
            '<' if chars.next_if_eq(&'<').is_some() => {
                if chars.next_if_eq(&'<').is_some() {
                    target = true;
                    continue;
                }
                let tabs = chars.next_if_eq(&'-').is_some();
                while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
                let (mut end, mut literal) = (String::new(), false);
                while let Some(c) = chars.next_if(|c| !SEPARATORS.contains(c)) {
                    match c {
                        '\'' | '"' | '\\' => literal = true,
                        other => end.push(other),
                    }
                }
                let names_only = shell
                    .steps
                    .last()
                    .is_some_and(|step| program_at(step).is_some_and(|at| only_names(&step[at])));
                heredocs.push(Heredoc { end, tabs, literal, names_only });
            }
            '<' | '>' => {
                while chars.next_if(|c| matches!(c, '>' | '&')).is_some() {}
                target = true;
            }
            '&' | '|' | ';' | '\n' | '(' | ')' | '`' => {
                shell.and_only = false;
                shell.steps.push(Vec::new());
                target = false;
                match c {
                    '(' => parentheses += 1,
                    ')' => parentheses = parentheses.saturating_sub(1),
                    '|' => heredocs.iter_mut().for_each(|heredoc| heredoc.names_only = false),
                    '\n' => {
                        for heredoc in heredocs.drain(..) {
                            // With no closing line it was not a here-document (`1 << 2`): read on as commands.
                            let Some(body) = heredoc_body(chars, &heredoc) else {
                                continue;
                            };
                            let expands = !heredoc.literal && (body.contains("$(") || body.contains('`'));
                            if !heredoc.names_only || expands {
                                let body = shell_steps(&body);
                                shell.inner.extend(body.steps.into_iter().chain(body.inner));
                            }
                        }
                    }
                    _ => {}
                }
            }
            '#' if word.is_none() => while chars.next_if(|c| *c != '\n').is_some() {},
            '\\' => match chars.next() {
                Some('\n') => {}
                Some(escaped) => word.get_or_insert_default().push(escaped),
                None => shell.and_only = false,
            },
            '\'' | '"' => {
                let quoted = word.get_or_insert_default();
                let start = quoted.len();
                let mut rest = chars.clone();
                let mut substituted = Vec::new();
                let closed = loop {
                    match rest.next() {
                        None => break false,
                        Some(end) if end == c => break true,
                        Some('\\') if c == '"' => match rest.next() {
                            None => break false,
                            Some('\n') => {}
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => quoted.push(escaped),
                            Some(other) => quoted.extend(['\\', other]),
                        },
                        // A substitution has its own quoting, so a quote inside it does not end this string.
                        Some(other) if c == '"' && (other == '`' || other == '$' && rest.next_if_eq(&'(').is_some()) => {
                            let (sub, ended) = scan(&mut rest, Some(if other == '`' { '`' } else { ')' }));
                            substituted.extend(sub.steps.into_iter().chain(sub.inner));
                            quoted.push_str("$()");
                            // All that was left has been read as commands; reading it again would double per level.
                            if !ended {
                                shell.and_only = false;
                                break true;
                            }
                        }
                        Some(other) => quoted.push(other),
                    }
                };
                if closed {
                    *chars = rest;
                    shell.inner.append(&mut substituted);
                } else {
                    // A quote that never closes is read as a plain character, so the lines after it are still seen.
                    quoted.truncate(start);
                    quoted.push(c);
                    shell.and_only = false;
                }
            }
            other => word.get_or_insert_default().push(other),
        }
    }
}

/// The body of `heredoc`, with `chars` moved past its closing line; `None`, and `chars` unmoved, when no line closes it.
fn heredoc_body(chars: &mut Peekable<Chars>, heredoc: &Heredoc) -> Option<String> {
    let mut rest = chars.clone();
    let (mut body, mut line) = (String::new(), String::new());
    loop {
        match rest.next() {
            Some(c) if c != '\n' => line.push(c),
            next => {
                let closing = if heredoc.tabs { line.trim_start_matches('\t') } else { &line };
                if closing == heredoc.end {
                    *chars = rest;
                    return Some(body);
                }
                next?;
                body.push_str(&line);
                body.push('\n');
                line.clear();
            }
        }
    }
}

/// Whether the verifier's brief said `surface: visual` and its report names an existing image.
fn saw_a_picture(child: &ChildEntry, cwd: &Path) -> bool {
    child.transcript.as_deref().is_some_and(|transcript| {
        frank_session::session::lane_report::brief_of(transcript)
            .is_some_and(|brief| brief_check::surface_is_visual(&brief))
            && !frank_session::session::lane_report::verifier_report_images(transcript, cwd)
                .is_empty()
    })
}

/// The files `sha` changes since it left `trunk`, so a later commit cannot hide an earlier change.
fn changed_files(cwd: &Path, sha: &str, trunk: &str) -> Option<Vec<String>> {
    // A head that merged trunk in has several merge bases with it: the diff from one of them carries the other
    // line's changes, which the head only holds. A path counts as the head's change when it differs from every base.
    let bases = brief_check::git(cwd, &["merge-base", "--all", trunk, sha])?;
    let mut changed: Option<BTreeSet<String>> = None;
    for base in String::from_utf8_lossy(&bases).split_whitespace() {
        let out = brief_check::git(
            cwd,
            &["diff", "--name-only", "--no-renames", "-z", base, sha],
        )?;
        let paths: BTreeSet<String> = String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        changed = Some(match changed {
            None => paths,
            Some(seen) => seen.intersection(&paths).cloned().collect(),
        });
    }
    changed.map(|paths| paths.into_iter().collect())
}
