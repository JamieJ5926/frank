//! The side-panel check a writer's brief runs. A skill names the paths a screen check judges (`check_covers:`) and the
//! command that judges them (`check_command:`). A writer whose `# Target` names one of those paths needs an `# Acceptance`
//! line that runs the command: `--bin` names the writer's own build, and extra flags are allowed unless they leave the
//! run comparing nothing. The rule holds only where the command's script is in the lane base, so a project without that
//! script, or an older base, is not held to it.
//!
//! Source: none (new code)

use std::path::Path;

use frank_fs::path_utils::{expand_tilde, lexical_normalize, resolve_existing_prefix};

use super::super::land::split_bin;
use super::skill_fronts::{ScreenCheck, covered, screen_checks};
use super::{
    Scope, Tracked, backtick_spans, exists, in_checkout, is_acceptance_line, names_tracked,
    sections, target_paths,
};

/// Flags with which the check judges no capture of the named build, or none at all.
const COMPARES_NOTHING: [&str; 4] = ["--help", "-h", "--changed-since", "--frame"];

/// Whether an `# Acceptance` line of `text` quotes a run of the check `words`, its `check_command:` without `--bin`,
/// that compares something. With `needs_bin` the line also names one build by a path, as the landing rule asks, in
/// either `--bin` spelling and at any place. `--tab` may narrow the run here, though not at landing.
fn runs(text: &str, words: &[&str], needs_bin: bool) -> bool {
    sections(text)
        .iter()
        .filter(|section| section.name == "Acceptance")
        .flat_map(|section| section.body.iter())
        .filter(|line| !line.fenced && is_acceptance_line(line.raw))
        .flat_map(|line| backtick_spans(line.text))
        .any(|span| {
            let (given, bins) = split_bin(span.split_whitespace());
            given.strip_prefix(words).is_some_and(|flags| {
                !flags.iter().any(|flag| {
                    let name = flag.split_once('=').map_or(*flag, |(name, _)| name);
                    COMPARES_NOTHING.contains(&name)
                })
            }) && (!needs_bin || matches!(bins[..], [path] if path.contains('/')))
        })
}

/// `path` without `.` and `..`. An absolute one, `~` expanded, also has the symlinks of its nearest existing parent
/// resolved, so a file the lane has yet to create is spelled under the checkout root `git` names.
fn on_disk(path: &str) -> String {
    let Ok(full) = expand_tilde(path) else {
        return path.to_owned();
    };
    let full = if full.is_absolute() {
        resolve_existing_prefix(&full)
    } else {
        lexical_normalize(&full)
    };
    full.to_string_lossy().into_owned()
}

/// One refusal per check whose script is in `tracked`'s lane base, a `# Target` path it covers, and no `# Acceptance`
/// line that runs its command.
fn unrun_screens(text: &str, tracked: &Tracked, checks: &[ScreenCheck]) -> Vec<String> {
    let targets = target_paths(text);
    checks
        .iter()
        .filter_map(|check| {
            let (words, bins) = split_bin(check.command.split_whitespace());
            let script = words.iter().copied().find(|word| word.contains('/'))?;
            if !exists(script, tracked) {
                return None;
            }
            // A Target is judged by its own path, and by the tracked files it names as a folder or a glob.
            let target = targets.iter().find(|target| {
                let path = on_disk(&target.path);
                let path = in_checkout(&path, tracked);
                covered(path, &check.covers)
                    || names_tracked(path, tracked, |file| covered(file, &check.covers))
            })?;
            if runs(text, &words, !bins.is_empty()) {
                return None;
            }
            Some(format!(
                "`# Target` names `{}`, which reaches a path the `{}` skill's `check_covers:` lists; add an `# Acceptance` line that runs the check: `- `{}` exits 0`",
                target.path, check.skill, check.command
            ))
        })
        .collect()
}

/// The refusals for the brief `text` at `scope`, judged against the screen checks the installed skills name. A
/// read-only brief is not held to them.
pub fn screen_problems(text: &str, scope: Scope, tracked: &Tracked) -> Vec<String> {
    if scope != Scope::Writer {
        return Vec::new();
    }
    unrun_screens(text, tracked, &screen_checks(Path::new(&tracked.root)))
}
