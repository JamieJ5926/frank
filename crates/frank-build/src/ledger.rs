//! The gate's step ledger: one row per phase of a gate run, in `data/gate-steps.tsv`. The gate writes them, and
//! `tools/build-slot.sh` writes its own four for the phases no gate row can see, under the same run id.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::refusal::{failed, Refusal};

/// The per-check timing file beside `gate-steps.tsv`, one row per check of a run.
const CHECK_TIMES_FILE: &str = "gate-check-times.tsv";

/// One timed step of a gate run. `scope` is what the step checked: empty when it checked no profile, else
/// `<profile>` (the whole profile) or `<profile>:<words>`.
/// `route` is the host the step ran on, empty when a runner may have sent the command to another machine.
pub(crate) struct StepRow {
    pub(crate) name: String,
    pub(crate) secs: u64,
    verdict: &'static str,
    time: String,
    checks: String,
    route: String,
    scope: String,
}

/// One passing row, for a phase whose seconds are measured with an `Instant` the caller holds (the process start).
pub(crate) fn row(name: &str, secs: f64) -> StepRow {
    StepRow { name: name.to_string(), secs: secs.round() as u64, verdict: "PASS", time: chrono::Local::now().format("%FT%T").to_string(), checks: String::new(), route: this_machine(), scope: String::new() }
}

/// The name of this machine, for a row's route; empty when it cannot be read as a name without control characters.
pub(crate) fn this_machine() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`, which is valid for the whole call.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let Some(end) = buf.iter().position(|&byte| byte == 0) else {
        return String::new();
    };
    match std::str::from_utf8(&buf[..end]) {
        Ok(name) if !name.chars().any(char::is_control) => name.to_string(),
        _ => String::new(),
    }
}

/// Times one gate step and appends its row to `rows`, with no scope and this machine as its route.
pub(crate) fn timed_step<T>(rows: &mut Vec<StepRow>, name: &str, f: impl FnOnce() -> Result<T, Refusal>) -> Result<T, Refusal> {
    scoped_step(rows, name, String::new(), this_machine(), f)
}

/// Times one gate step and appends its row to `rows`: name, seconds, verdict, local time, the failed check names (empty when
/// none failed), then `route` and `scope`. Each phase's seconds are rounded, not floored: a floor loses up to a second per row,
/// and a gate writes about twenty rows, so the rows of a run would add up to less than the seconds the run took.
pub(crate) fn scoped_step<T>(rows: &mut Vec<StepRow>, name: &str, scope: String, route: String, f: impl FnOnce() -> Result<T, Refusal>) -> Result<T, Refusal> {
    let started = std::time::Instant::now();
    let res = f();
    let (verdict, checks) = match &res {
        Ok(_) => ("PASS", String::new()),
        Err(refusal) => ("FAIL", failed_checks(refusal)),
    };
    rows.push(StepRow { name: name.to_string(), secs: started.elapsed().as_secs_f64().round() as u64, verdict, time: chrono::Local::now().format("%FT%T").to_string(), checks, route, scope });
    res
}

/// The names that `shell_checks: FAILED check(s): <entries>` prints on the refusal's lines, comma separated; empty when it names none.
/// An entry is a bare name, or `name (cause)` where the cause may hold spaces and parentheses: the cause is skipped by depth.
/// A token of only parens holding a ')' (a bare ')' or '()') is cause text, not the wrapper's close (see the loop),
/// so a legacy cause holding a lone ')' does not end early and leak its remaining words as names, and a cause
/// ending in a paren-only word does not drop the names after it.
fn failed_checks(refusal: &Refusal) -> String {
    let text = refusal.to_string();
    let Some(entries) = text.lines().find_map(|line| line.strip_prefix("shell_checks: FAILED check(s): ")) else {
        return String::new();
    };
    let mut names = Vec::new();
    let mut depth: i32 = 0;
    for token in entries.split_whitespace() {
        // The producer writes the wrapper as `(${cause})`, so its closing ')' is attached to the last cause word
        // (or to its '('), never a token of its own; a standalone ')' token can therefore only come from inside a
        // legacy cause, e.g. `(expected ) got none)`. Counting it would close the cause early. At depth 0 such a
        // token is a stray closer, never a name either. A paren-only token holding a ')' (`()` at the end of a
        // cause, `a (last word ()) b`) nets depth unchanged but was pushed at depth 0 under the old rule, opening
        // a depth re-entry that swallowed the following names; treat it the same way. `shell_checks.sh` strips
        // parens from new causes, so this only hardens lines written before that strip.
        if !token.is_empty()
            && token.chars().all(|c| c == '(' || c == ')')
            && token.contains(')')
            && (!token.starts_with('(')
                || token.matches('(').count() as i32 - token.matches(')').count() as i32 >= 0)
        {
            continue;
        }
        if depth == 0 && !token.starts_with('(') && !token.contains(')') {
            // Count this token's parens below even when a name carries its cause's '(' attached (`name(cause`):
            // the name is the part before the '(' and the '(' still opens the cause.
            names.push(token.split('(').next().unwrap_or(token));
        }
        depth = (depth + token.matches('(').count() as i32 - token.matches(')').count() as i32).max(0);
    }
    names.join(",")
}

/// The per-check timing file of one run: the check step's `FRANK_GATE_SLOT_TIMES`, read and removed by `flush_steps`.
pub(crate) fn check_times_path(run_id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("frank-gate-check-times-{run_id}.tsv"))
}

/// Reads and removes the per-check timing file of `run_id`; empty when no check step ran.
pub(crate) fn take_check_times(run_id: &str) -> Result<String, Refusal> {
    let path = check_times_path(run_id);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(Refusal::Failed(format!("reading {}: {e}", path.display()))),
    };
    fs::remove_file(&path).map_err(|e| Refusal::Failed(format!("removing {}: {e}", path.display())))?;
    Ok(text)
}

/// Appends `text` to the file at `path`, creating its directory first.
fn append(path: &Path, text: &str) -> Result<(), Refusal> {
    let io_err = |e| Refusal::Failed(format!("writing {}: {e}", path.display()));
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) { fs::create_dir_all(dir).map_err(io_err)?; }
    fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes())).map_err(io_err)
}

/// Appends the timed step rows of a gate run to `data/gate-steps.tsv` in the 13-field ledger format, and the run's per-check
/// timings to `gate-check-times.tsv` beside it, each row with the run id, branch and head it belongs to.
/// The cells, 1-based: 1 run id, 2 branch, 3 head (8 chars), 4 step name, 5 seconds, 6 verdict, 7 local time, 8 failed checks,
/// 9 empty, 10 route, 11 scope, 12 lane, 13 unit. Cell 9 stays empty because `tools/land-branch.sh`'s `memo_step` reads it as
/// the gated base sha.
pub(crate) fn flush_steps(run_id: &str, branch: &str, head: &str, rows: &[StepRow]) -> Result<(), Refusal> {
    let file = crate::settings::default_gate_steps_file().map_err(failed)?;
    let (sha, lane, unit) = (&head[..head.len().min(8)], branch.strip_prefix("frank/lane/").unwrap_or(""), branch.strip_prefix("fix/").unwrap_or(""));
    let mut buf = String::new();
    for StepRow { name, secs, verdict, time, checks, route, scope } in rows {
        buf.push_str(&format!("{run_id}\t{branch}\t{sha}\t{name}\t{secs}\t{verdict}\t{time}\t{checks}\t\t{route}\t{scope}\t{lane}\t{unit}\n"));
    }
    append(&file, &buf)?;
    let checks = take_check_times(run_id)?;
    if !checks.is_empty() {
        let ts = chrono::Local::now().format("%FT%T").to_string();
        let buf: String = checks.lines().map(|line| format!("{run_id}\t{branch}\t{sha}\t{line}\t{ts}\n")).collect();
        append(&file.with_file_name(CHECK_TIMES_FILE), &buf)?;
    }
    Ok(())
}
