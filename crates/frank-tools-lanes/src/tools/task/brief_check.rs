//! The brief contract a `task` item meets before any child spawns; `task.briefCheck` turns it on by default.
//! Every brief must be free of unfilled placeholders. A strict brief (`strict_brief`: factory.enabled on, or its seat
//! has a playbook) of a writer needs a non-empty `# Target`, `# Change` and `# Acceptance`, a backticked multi-word command
//! on each Acceptance check line, a `placement:` line when its playbook is in task.placementPlaybooks, and one `metric:`
//! line (`metric: <id> up|down`, or `metric: none` with an observable). A plain writer's brief (a helper type with no
//! playbook) needs only a `# Done when` or `# Acceptance` section with a line under it. A prose line under `# Acceptance`
//! is no check, and a `##` heading ends it. A brief with no `playbook:` line gets
//! `task.defaultPlaybook` only in the child's brief, after this check runs (`spawn::brief_text`). A writer's `# Target`
//! paths must exist at the lane base unless the line says `(new)`. Source: the planning vault's brief checker, not in this repository.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_archive::session_archive::lanes_tsv::lanes_tsv_records_since;
use frank_archive::session_archive::{LaneRecord, full_sha_in};
use frank_lanes::children::{ChildId, ChildRow};
use frank_loader::Seat;
use frank_session::session::lane_report::brief_of;
use frank_types::ToolName;
use globset::Glob;
use regex::Regex;

use frank_tools::{edit, write};

use super::brief_check_cache::{
    DormantFingerprint, aim_of, branches_at, commits_at, dormant_stamp, dot_git_missing,
    landed_commits_at, lane_brief, lane_started_ms, record_belongs, same_sha,
};
use super::brief_check_metric::metric_problems;
use super::brief_check_rows::head_problems;
use super::label::label_of;
use super::names::child_tool_names;
use super::params::TaskItem;
use super::verifier_build::verifier_build_problem;
use frank_archive::session_archive::head_sha_of;

pub use super::brief_check_cache::known_lanes;
#[path = "brief_check_panel.rs"]
mod brief_check_panel;
#[path = "skill_fronts.rs"]
pub(super) mod skill_fronts;
pub use brief_check_panel::screen_problems;
pub use super::brief_check_repeat::{
    KnownLane, LaneAim, Launch, fingerprint, goal_of, overlap_percent, repeat_refusal, supersedes,
};
pub(super) use super::brief_check_repeat::REPEAT_WINDOW_DAYS;

/// Each required section and the line that satisfies it. Refusals quote these, so the rule and
/// the form the model is told to write come from one place.
const SECTIONS: [(&str, &str); 3] = [
    ("Target", "`crates/x/src/lib.rs`"),
    ("Change", "Add a `--json` flag to the `list` command."),
    ("Acceptance", "- `cargo test -p x` exits 0"),
];
/// The body entry `sections` records for a fence line.
pub(super) const FENCE_MARK: &str = "`fence`";
/// Trimmed from both ends of a candidate Target path token.
pub(super) const TOKEN_TRIM: &[char] = &['`', '"', '\'', '(', ')', '[', ']', ',', ';', ':'];
const PLACEHOLDER_EXAMPLE: &str = "`{FILE}` becomes `src/lib.rs`";
const ACCEPTANCE_FORM: &str = "write it as a backticked command of more than one word, e.g. `- `cargo test -p x` exits 0`; a quoted observable may follow the command but cannot replace it, so `- the card shows \"done\"` is refused, because the receipts check at landing needs the command";
/// The label a writer brief's placement line opens with.
const PLACEMENT_LABEL: &str = "placement:";
/// Words the reason after the placement value needs at least: a bare value says nothing about why.
const MIN_PLACEMENT_REASON_WORDS: usize = 3;
/// Where the placement rule and its values are argued.
const PLACEMENT_AUDIT: &str = "the placement rule in docs://docs/issue-brief.md";
/// The label a brief's surface line opens with.
const SURFACE_LABEL: &str = "surface:";
/// The one surface value a brief may name.
const SURFACE_VISUAL: &str = "visual";
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{[A-Z][A-Z_]*\}|\{\{\s*\w+\s*\}\}").expect("static pattern is valid")
});
static SLOT_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:orders|delegable):").expect("static pattern is valid"));
/// A fence opens and closes on a backtick line at column 0 only, as the Acceptance parse in
/// `tools/check-receipts.py` reads it; an indented or `~~~` line is body text.
static FENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^`{3,}").expect("static pattern is valid"));
static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^# (.*\S)\s*$").expect("static pattern is valid"));
/// Any heading line that is not `# Name`: a `## ` or deeper line, or a bare `#`. Under `# Acceptance` it
/// ends the section and opens none, as `HEADING` in `tools/check-receipts.py` does.
static ANY_HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#+(?:\s|$)").expect("static pattern is valid"));
/// The heading a plain writer's brief ends with: `# Done when` or `# Acceptance`, in any case, at `#` or `##`.
static PLAIN_HEADING: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^#{1,2}\s+(?:done when|acceptance)\s*$").ok());
static BACKTICKED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`[^`]+`").expect("static pattern is valid"));
/// A placeholder such as `<path>` or `<crate>`: a lowercase name in angle brackets. A Rust generic
/// such as `Vec<String>` is not one.
static ANGLE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[a-z][\w./-]*>").expect("static pattern is valid"));
static NEW_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bnew\b").expect("static pattern is valid"));
/// A verifier's `claim <sha> in build <sha>: yes|no` line, anchored at a line start; group 1 is the claimed sha.
static VERIFIER_CLAIM: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^claim ([0-9a-f]{7,40}) in build [0-9a-f]{7,40}(?:-dirty)?: (?:yes|no)\b").ok()
});
/// The escape keywords in a brief, case-insensitive: `touches-again`, and `supersedes` kept for older briefs.
pub(super) static SKIP_WORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:supersedes|touches-again)").ok());
/// One id after a skip keyword: optional separators (whitespace, commas, other punctuation such as a
/// backtick), then `lane-` or bare digits; group 1 is the number, so trailing punctuation is not part of it.
pub(super) static SKIP_ID: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[^\w]*(?:lane-)?([0-9]+)").ok());

/// One top-level `# Heading` outside a fence and its non-blank body lines, each with its 1-based
/// line number.
pub(super) struct Section<'a> {
    pub(super) name: &'a str,
    pub(super) body: Vec<BodyLine<'a>>,
}

/// One body line of a section: its 1-based number, the line trimmed (`text`), the line as written
/// (`raw`, so a bullet is read at column 0 as `tools/check-receipts.py` reads it), and whether a fence holds it.
pub(super) struct BodyLine<'a> {
    number: usize,
    pub(super) text: &'a str,
    raw: &'a str,
    fenced: bool,
}

/// Splits `text` into its top-level sections. A section ends at the next `# ` heading, at a heading line
/// `ANY_HEADING` under `# Acceptance`, or at an `orders:` or `delegable:` slot line; a fence line counts as body.
pub(super) fn sections(text: &str) -> Vec<Section<'_>> {
    let mut found: Vec<Section<'_>> = Vec::new();
    let mut open: Option<usize> = None;
    let mut fenced = false;
    // Set once a heading other than `# Acceptance` follows the Acceptance section: `sections` opens no Acceptance section after it.
    let mut acceptance_ended = false;
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if FENCE.is_match(line) {
            fenced = !fenced;
            if let Some(at) = open {
                found[at].body.push(BodyLine {
                    number,
                    text: FENCE_MARK,
                    raw: line,
                    fenced: true,
                });
            }
            continue;
        }
        if fenced {
            if let Some(at) = open.filter(|_| !line.trim().is_empty()) {
                found[at].body.push(BodyLine {
                    number,
                    text: line.trim(),
                    raw: line,
                    fenced: true,
                });
            }
        } else if SLOT_LINE.is_match(line) {
            open = None;
        } else if let Some(heading) = HEADING.captures(line) {
            let name = heading.get(1).map_or("", |m| m.as_str());
            if name != "Acceptance" && found.iter().any(|s| s.name == "Acceptance") {
                acceptance_ended = true;
            }
            open = match found.iter().position(|s| s.name == name) {
                // `sections` reads the Acceptance section up to the first heading that is not
                // `# Acceptance`, so a later Acceptance heading is no check.
                Some(_) if name == "Acceptance" && acceptance_ended => None,
                Some(at) => Some(at),
                None => {
                    found.push(Section {
                        name,
                        body: Vec::new(),
                    });
                    Some(found.len() - 1)
                }
            };
        } else if ANY_HEADING.is_match(line) {
            // A `##` line ends the Acceptance section; under any other section it is body text.
            if found.iter().any(|s| s.name == "Acceptance") {
                acceptance_ended = true;
            }
            if open.is_some_and(|at| found[at].name == "Acceptance") {
                open = None;
            } else if let Some(at) = open {
                found[at].body.push(BodyLine {
                    number,
                    text: line.trim(),
                    raw: line,
                    fenced: false,
                });
            }
        } else if let Some(at) = open.filter(|_| !line.trim().is_empty()) {
            found[at].body.push(BodyLine {
                number,
                text: line.trim(),
                raw: line,
                fenced: false,
            });
        }
    }
    found
}

/// The one definition of a command the receipts check accepts, `is_command` in
/// `tools/check-receipts.py`: more than one word, or a `./` path, and the first word does not end
/// in `:`.
fn is_command_span(span: &str) -> bool {
    let words: Vec<&str> = span.split_whitespace().collect();
    match words.first() {
        None => false,
        Some(first) => !first.ends_with(':') && (words.len() > 1 || first.starts_with("./")),
    }
}

/// The backticked spans of one line, cut as `SPAN` in `tools/check-receipts.py` cuts them: a run of
/// N backticks not inside a longer run, closed by the first later run of exactly N.
fn backtick_spans(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let run_at = |start: usize| bytes[start..].iter().take_while(|&&b| b == b'`').count();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let n = run_at(i);
        let body = i + n;
        let close = (body + 1..bytes.len()).find(|&k| bytes[k - 1] != b'`' && run_at(k) == n);
        match close {
            Some(k) => {
                spans.push(&line[body..k]);
                i = k + n;
            }
            None => i = body,
        }
    }
    spans
}

/// A command span that holds a placeholder: its command could never be quoted verbatim in a report.
fn is_placeholder_command(span: &str) -> bool {
    is_command_span(span) && ANGLE_PLACEHOLDER.is_match(span)
}

/// Whether a line quotes a command the receipts check can find. A line that quotes a placeholder
/// command is not verifiable.
fn is_verifiable(line: &str) -> bool {
    let spans = backtick_spans(line);
    !spans.iter().any(|span| is_placeholder_command(span)) && spans.into_iter().any(is_command_span)
}

/// Whether a line under `# Acceptance` is a check: a `- ` bullet always is (a bullet that quotes no
/// command is refused), and any other line is one only when it quotes a command span, the rule
/// `tools/check-receipts.py` reads a plain line by. A prose line is no check.
fn is_acceptance_line(line: &str) -> bool {
    line.starts_with("- ") || backtick_spans(line).into_iter().any(is_command_span)
}

/// Whether a section holds a line its heading asks for: any body line, or for Acceptance a check.
fn holds_what_it_asks(section: &Section<'_>) -> bool {
    section.body.iter().any(|line| {
        if section.name == "Acceptance" {
            !line.fenced && is_acceptance_line(line.raw)
        } else {
            line.text != FENCE_MARK
        }
    })
}

/// The contract a child is held to, by the tools it runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Writer,
    ReadOnly,
}

/// The one answer to whether a child of `seat` writes, from the tools its lane keeps: the seat's own
/// list (else `defaults`), cut by `reader_roles` and the spawning run's `ceiling`. Writer: runs with
/// `edit` (its scope is unenforced), or with a `write` not confined to `research`/`scratch` by first
/// segment exactly. No scope entry, or `write` listed twice (loader keeps only the last globs per
/// name) means writer, never a silent downgrade; so does an unconfigured seat, whose refusal comes
/// from the spawn.
pub fn seat_scope(
    catalog: frank_tool_api::dispatch::Catalog,
    seat: Option<&Seat>,
    defaults: &[ToolName],
    reader_roles: &[String],
    ceiling: Option<&[ToolName]>,
) -> Scope {
    let Some(seat) = seat else { return Scope::Writer };
    // Depth only decides whether the child keeps `task`, which no scope reads.
    let mut tools = child_tool_names(catalog, seat, defaults, reader_roles, 0, u16::MAX);
    if let Some(ceiling) = ceiling {
        tools.retain(|name| ceiling.contains(name));
    }
    if tools.contains(&edit::NAME) { return Scope::Writer; }
    if !tools.contains(&write::NAME) { return Scope::ReadOnly; }
    let Some(scopes) = seat.tool_scopes.get("write") else { return Scope::Writer };
    let twice = seat.tools.as_deref().is_some_and(|l| l.iter().filter(|e| e.eq_ignore_ascii_case("write")).count() > 1);
    let rooted = |g: &str| matches!(g.split('/').next().unwrap_or(g), "research" | "scratch");
    if twice || seat.tools.is_none() || !scopes.iter().all(|g| rooted(g)) { Scope::Writer } else { Scope::ReadOnly }
}

/// The playbook file name the brief's `playbook:` label names (same rule as the workflow check).
pub fn playbook_of(text: &str) -> Option<String> {
    // By path or skill address; the run's playbook is the file name.
    let token = frank_loader::workflow_check::playbook_named(text)?;
    let file = token.rsplit(['/', ':']).next()?;
    (!file.is_empty()).then(|| file.to_owned())
}

/// The placement rule a writer's brief is held to: the playbook file the brief runs (`playbook`), the
/// playbook names that need a `placement:` line (`task.placementPlaybooks`), and the values that line
/// may take (`task.placementValues`).
pub struct PlacementRule<'a> {
    pub playbook: Option<&'a str>,
    pub playbooks: &'a [String],
    pub values: &'a [String],
}

/// The `placement:` problems of a brief whose playbook `rule` names: the line is missing, names no
/// allowed value, or gives a reason shorter than `MIN_PLACEMENT_REASON_WORDS` words. Empty when the
/// playbook is not listed.
fn placement_problems(text: &str, rule: &PlacementRule<'_>) -> Vec<String> {
    let Some(playbook) = rule
        .playbook
        .filter(|name| rule.playbooks.iter().any(|listed| listed == name))
    else {
        return Vec::new();
    };
    let allowed = rule.values.join(", ");
    let Some((index, line)) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.trim_start().starts_with(PLACEMENT_LABEL))
    else {
        return vec![format!(
            "`placement:` line is missing; a `{playbook}` brief must name where the feature lives: write `placement: <value> - <one reason>` with <value> one of {allowed}; read {PLACEMENT_AUDIT}"
        )];
    };
    let rest = line.trim_start()[PLACEMENT_LABEL.len()..].trim();
    let value = rest.split_whitespace().next().unwrap_or_default();
    let reason = rest[value.len()..]
        .trim_matches(|c: char| c.is_whitespace() || "-\u{2013}\u{2014}:".contains(c));
    let mut out = Vec::new();
    if !rule.values.iter().any(|listed| listed == value) {
        out.push(format!(
            "line {}: `placement: {value}` names no allowed value; use one of {allowed}; read {PLACEMENT_AUDIT}",
            index + 1
        ));
    }
    if reason.split_whitespace().count() < MIN_PLACEMENT_REASON_WORDS {
        out.push(format!(
            "line {}: the `placement:` line needs a reason of at least {MIN_PLACEMENT_REASON_WORDS} words after the value, e.g. `placement: extension - the command only needs stdout and an exit status`",
            index + 1
        ));
    }
    out
}

/// Whether the brief names `surface: visual` on its `surface:` line.
pub(super) fn surface_is_visual(text: &str) -> bool {
    text.lines()
        .find_map(|line| line.trim().strip_prefix(SURFACE_LABEL))
        .is_some_and(|value| value.trim() == SURFACE_VISUAL)
}

/// Whether a `# Done when` or `# Acceptance` section, any case and `#` or `##`, has a non-blank line under it before the
/// next heading.
fn plain_section_holds(text: &str) -> bool {
    let mut open = false;
    for line in text.lines() {
        if ANY_HEADING.is_match(line) {
            open = PLAIN_HEADING.as_ref().is_some_and(|heading| heading.is_match(line));
        } else if open && !line.trim().is_empty() {
            return true;
        }
    }
    false
}

/// One message per defect in the brief `text` at `scope`. Empty when the brief is complete. A strict brief gets every
/// rule; a plain writer's brief gets the placeholder rule and the `plain_section_holds` rule only.
pub fn problems(
    text: &str,
    scope: Scope,
    strict: bool,
    placement: &PlacementRule<'_>,
    metric_list: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        for placeholder in PLACEHOLDER.find_iter(line) {
            out.push(format!(
                "line {}: unfilled placeholder {}; replace it with the real value, e.g. {PLACEHOLDER_EXAMPLE}",
                index + 1,
                placeholder.as_str()
            ));
        }
    }
    if scope == Scope::ReadOnly {
        return out;
    }
    if !strict {
        if !plain_section_holds(text) {
            out.push("`# Done when` is missing or has no line under it: add a `# Done when` heading and one line for each thing that must be true at the end, e.g. `# Done when` / `- the CV fits one page and every date matches the notes`".to_owned());
        }
        return out;
    }
    let found = sections(text);
    for (name, example) in SECTIONS {
        if !found
            .iter()
            .any(|section| section.name == name && holds_what_it_asks(section))
        {
            out.push(format!(
                "`# {name}` is missing or has no line that counts; put one under a `# {name}` heading, e.g. {example}"
            ));
        }
    }
    out.extend(placement_problems(text, placement));
    out.extend(metric_problems(text, metric_list));
    for section in found.iter().filter(|section| section.name == "Acceptance") {
        for body in &section.body {
            // A fenced line and a prose line are not acceptance lines (this loop skips a fenced body line, and `is_acceptance_line` rejects a prose one).
            let (number, line) = (body.number, body.text);
            if body.fenced || !is_acceptance_line(body.raw) {
                continue;
            }
            if backtick_spans(line)
                .iter()
                .any(|span| is_placeholder_command(span))
            {
                out.push(format!(
                    "line {number}: acceptance line quotes a placeholder such as `<crate>`, not a command: {line}; {ACCEPTANCE_FORM}"
                ));
            } else if !is_verifiable(line) {
                out.push(format!(
                    "line {number}: acceptance line has no backticked command of more than one word: {line}; {ACCEPTANCE_FORM}"
                ));
            }
        }
    }
    out
}

/// The brief a named playbook produces: its skeleton filled with `parts`, then `free` appended. The task
/// tool's `playbook` form and `frank lane spawn --playbook` both fill through it.
pub fn playbook_brief(
    playbook: &str,
    parts: &frank_loader::brief::BriefParts<'_>,
    free: Option<&str>,
    playbooks: &[frank_loader::playbook::PlaybookFile],
    briefs: Option<&Path>,
    seed: &Path,
    globals: &frank_loader::template::Globals<'_>,
) -> Result<String, String> {
    let mut text =
        frank_loader::brief::named(briefs, seed, playbooks, playbook, parts, free, globals)
            .map_err(|error| error.to_string())?;
    if let Some(free) = free {
        text.push('\n');
        text.push_str(free);
    }
    Ok(text)
}

/// The refusal lines for one brief's defects, each led by `prefix`. The task tool and `frank lane spawn`
/// print their refusals through it.
pub fn refusal_lines(prefix: &str, problems: Vec<String>) -> Vec<String> {
    problems
        .into_iter()
        .map(|problem| format!("{prefix}: {problem}"))
        .collect()
}

/// Every defect in one brief at `scope`: `problems`, plus, when a checkout is given, a writer's paths that are
/// missing from `tracked` and the screen checks its Acceptance leaves unrun.
pub fn check_brief(
    text: &str,
    scope: Scope,
    strict: bool,
    tracked: Option<&Tracked>,
    placement: &PlacementRule<'_>,
    metric_list: &str,
) -> Vec<String> {
    let mut out = problems(text, scope, strict, placement, metric_list);
    if strict && let (Scope::Writer, Some(tracked)) = (scope, tracked) {
        out.extend(missing_targets(text, tracked));
        out.extend(missing_acceptance_paths(text, tracked));
        out.extend(screen_problems(text, scope, tracked));
    }
    out
}

/// Whether the incoming requested model `a` and a running child's stored model `b` name the same model:
/// both non-empty after trimming, and equal or equal up to a provider prefix, so the stored
/// `meta/muse-ember-1.1` matches a launch naming `vercel/meta/muse-ember-1.1`, and vice versa.
pub(super) fn models_match(a: Option<&str>, b: &str) -> bool {
    let Some(a) = a.map(str::trim).filter(|text| !text.is_empty()) else {
        return false;
    };
    let b = b.trim();
    if b.is_empty() {
        return false;
    }
    // `text` ends with `model` as a whole `/`-separated segment: `vercel/meta/muse-ember-1.1` ends with
    // the segment `meta/muse-ember-1.1` preceded by `/`, which is `a.ends_with('/' + b)` without allocating it.
    let segment = |text: &str, model: &str| {
        text.len() > model.len()
            && text.ends_with(model)
            && text.as_bytes()[text.len() - model.len() - 1] == b'/'
    };
    a == b || segment(a, b) || segment(b, a)
}

/// The review-head and build problems of a reviewer or verifier brief (`head_problems`). With `factory` on, a verifier
/// brief must name the build it checks, which may be a scripted pair still to come; with it off a verifier checks any
/// result, so a brief that names no head has no head to compare and passes. `machines` are the names of the other machines
/// the settings list. Holding that build's scripted pair is not decided here: the spawn holds it once the batch is
/// admitted, so a refused batch pins no pair.
pub(crate) fn review_head_problems(
    seat: &str,
    brief: &str,
    verifier: bool,
    factory: bool,
    model: Option<&str>,
    owner: Option<&ChildId>,
    rows: &[ChildRow],
    dir: &Path,
    cheap_reviewers: &[String],
    machines: &[String],
) -> Vec<String> {
    if verifier {
        if factory {
            if let Some(problem) = verifier_build_problem(brief, machines) {
                return vec![problem];
            }
        } else if head_sha_of(brief).ok().flatten().is_none() {
            return Vec::new();
        }
    }
    head_problems(seat, brief, verifier, model, owner, rows, dir, cheap_reviewers)
}

/// The head a verifier's report names: the claimed sha on its `claim` line, the line the verifier seat opens its
/// report with. `None` when no claim line parses, and the caller falls back to the brief's head.
pub(super) fn verifier_claim_head(report: &str) -> Option<String> {
    VERIFIER_CLAIM
        .as_ref()
        .and_then(|pattern| pattern.captures(report))
        .map(|found| found[1].to_owned())
}

/// The brief a child ran with as `task amend` left it: the transcript's `original_brief`, which applies
/// every `brief_amend`. The launch-time copy stands in when the transcript cannot be read.
pub(super) fn effective_brief(transcript: Option<&Path>, launch: Option<&str>) -> Option<String> {
    transcript
        .and_then(brief_of)
        .or_else(|| launch.map(str::to_owned))
}

/// Resolves each distinct sha at most once in the item's checkout `dir`, for one `same_commit` scan.
/// `prefetch` resolves all the shas it is given in one `git cat-file --batch-check` process; an
/// unprefetched sha resolves through `full_sha_in` on first use. Both sides of a comparison resolve:
/// their full shas are compared. One side resolves: its full sha is compared with the other side's
/// text. Neither resolves: the lower-case texts are compared. A short sha is the same commit as a
/// longer one it is a prefix of only when git reads the short sha as exactly one object there
/// (`ambiguous` is `Some(false)`), so `the head 14e6845a` names the full sha, and an ambiguous or
/// unanswered abbreviation matches by its exact text only.
pub(super) struct CommitCache<'a> {
    dir: &'a Path,
    full: HashMap<String, Option<String>>,
    ambiguous: HashMap<String, Option<bool>>,
}

impl<'a> CommitCache<'a> {
    pub(super) fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            full: HashMap::new(),
            ambiguous: HashMap::new(),
        }
    }

    /// Resolves every distinct sha in `shas` that is not resolved yet and is a hex object name in
    /// one `git cat-file --batch-check` process. A missing, ambiguous or non-commit name resolves
    /// to `None`; a git that cannot run resolves every pending name to `None`.
    pub(super) fn prefetch<'s>(&mut self, shas: impl IntoIterator<Item = &'s str>) {
        let mut pending: Vec<String> = Vec::new();
        for sha in shas {
            let key = sha.to_ascii_lowercase();
            if key.is_empty()
                || self.full.contains_key(&key)
                || pending.contains(&key)
                || !key.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                continue;
            }
            pending.push(key);
        }
        if pending.is_empty() {
            return;
        }
        let input: String = pending
            .iter()
            .map(|sha| format!("{sha}^{{commit}}\n"))
            .collect();
        let output = self.batch_full_shas(&input);
        let mut lines = output.as_deref().unwrap_or("").lines();
        for sha in pending {
            let resolved = lines.next().and_then(|line| {
                let mut fields = line.split(' ');
                let oid = fields.next()?;
                (fields.next()? == "commit").then(|| oid.to_owned())
            });
            self.full.insert(sha, resolved);
        }
    }

    /// Runs one `git -C dir cat-file --batch-check` with `input` on stdin, returning its stdout when
    /// the process starts and exits successfully.
    fn batch_full_shas(&self, input: &str) -> Option<String> {
        use std::io::Write;
        use std::process::Stdio;

        let mut child = Command::new("git")
            .arg("-C")
            .arg(self.dir)
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        let (written, output) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(input.as_bytes()));
            let output = child.wait_with_output();
            (writer.join(), output)
        });
        let output = output.ok()?;
        written.ok()?.ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn full_sha(&mut self, sha: &str) -> Option<String> {
        if !self.full.contains_key(sha) {
            let resolved = full_sha_in(self.dir, sha);
            self.full.insert(sha.to_owned(), resolved);
        }
        self.full.get(sha).cloned().flatten()
    }

    pub(super) fn same_commit(&mut self, a: &str, b: &str) -> bool {
        let a = a.to_ascii_lowercase();
        let b = b.to_ascii_lowercase();
        let fa = self.full_sha(&a);
        let fb = self.full_sha(&b);
        match (fa, fb) {
            (Some(a), Some(b)) => a == b,
            (Some(full), None) => self.names_commit(&full, &b),
            (None, Some(full)) => self.names_commit(&full, &a),
            (None, None) => a == b || self.prefix_names(&a, &b) || self.prefix_names(&b, &a),
        }
    }

    /// Whether the full sha `full` is the commit `text` names: the same text, or a prefix `prefix_names` accepts.
    fn names_commit(&mut self, full: &str, text: &str) -> bool {
        full == text || self.prefix_names(text, full)
    }

    /// Whether `short` is an abbreviation of `long` that names the same commit: at least 7 characters, a prefix
    /// of `long`, and git reads it as exactly one object in `dir`.
    fn prefix_names(&mut self, short: &str, long: &str) -> bool {
        short.len() >= 7 && long.starts_with(short) && self.ambiguous(short) == Some(false)
    }

    /// Whether git reads `short` as more than one object in `dir`: `Some(true)` when several share the prefix,
    /// `Some(false)` when exactly one does, `None` when git gives no answer there (no repository, the command
    /// fails, or no object carries the prefix).
    fn ambiguous(&mut self, short: &str) -> Option<bool> {
        if !self.ambiguous.contains_key(short) {
            let answer = git(self.dir, &["rev-parse", &format!("--disambiguate={short}")]).map(|objects| {
                match String::from_utf8_lossy(&objects).lines().count() {
                    0 => None,
                    1 => Some(false),
                    _ => Some(true),
                }
            }).flatten();
            self.ambiguous.insert(short.to_owned(), answer);
        }
        self.ambiguous[short]
    }
}

/// The item's seat against the playbook's row in `lanes.playbookRoles`. A seat whose own playbook names it as that row's role is fixed by the table, so a brief naming another row's playbook sends it another seat's steps. A seat whose own playbook is empty or names another role is general and runs whatever its brief names; no row earns nothing; a reader seat with a reader playbook keeps working. The second vector is a note, not a refusal, when the table cannot be read.
pub fn playbook_problems(
    seat: &str,
    playbook: Option<&str>,
    own: &str,
    table: &std::path::Path,
    read_only_seats: &[String],
) -> (Vec<String>, Vec<String>) {
    let Some(playbook) = playbook else {
        return (Vec::new(), Vec::new());
    };
    if own.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let own_role = match frank_loader::playbook_roles::role_for(table, own) {
        Ok(Some(entry)) => entry.role,
        Ok(None) => return (Vec::new(), Vec::new()),
        Err(error) => return (Vec::new(), vec![format!("no seat/playbook check: {error:#}")]),
    };
    if own_role != seat {
        return (Vec::new(), Vec::new());
    }
    let named_role = match frank_loader::playbook_roles::role_for(table, playbook) {
        Ok(Some(entry)) => entry.role,
        Ok(None) => return (Vec::new(), Vec::new()),
        Err(error) => return (Vec::new(), vec![format!("no seat/playbook check: {error:#}")]),
    };
    if named_role == seat
        || (frank_tool_trait::reader_role::is_reader_role(Some(seat), read_only_seats)
            && frank_tool_trait::reader_role::is_reader_role(Some(&named_role), read_only_seats))
    {
        return (Vec::new(), Vec::new());
    }
    (
        vec![format!(
            "the `{playbook}` playbook belongs to the {named_role} seat, but this item's seat is {seat}, which runs {own}; launch it with seat {named_role}, or launch {seat} with its own playbook"
        )],
        Vec::new(),
    )
}

/// One path a writer's `# Target` names. `creates` is set when its line says `new` outside a
/// backticked span, as `(new)` or `-> new crate` does.
pub struct TargetPath {
    pub path: String,
    pub creates: bool,
}

/// A bare word names a path when it has a `/` and holds a `*` or a `.`, or ends in `/`. `OWNERS/MANIFEST`,
/// `text*` and `**Files:**` are not paths.
fn bare_path_word(word: &str) -> bool {
    word.contains('/') && (word.contains(['*', '.']) || word.ends_with('/'))
}

/// The path a raw token names: its surrounding punctuation goes first, then a leading `./`, a `#symbol`
/// suffix, a `:line` suffix and trailing `.` or `/`. A colon starts a line selector when the text from it to the end
/// of the token is all selector-shaped chunks, so a colon inside a name, as in `notes/2026-11-08T10:30.md` or
/// `logs/app.2026-11-08T10:30.log`, is part of the path, and `logs/app.2026-11-08T10:30.log:12` names
/// `logs/app.2026-11-08T10:30.log`. `None` for a URL other than file://, which names its local path, a markdown-bold
/// word or an `origin/` ref. A file:// path and an absolute path name the real path of an existing file.
fn path_of(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(TOKEN_TRIM);
    // A file:// URL names a local file: it is judged as the plain path expand_path resolves it to, the same
    // resolution touched_paths uses. Any other URL is no path.
    let file_url = trimmed.starts_with("file://");
    let local;
    let token = if file_url {
        local = frank_fs::path_utils::expand_path(trimmed)
            .ok()?
            .to_string_lossy()
            .into_owned();
        local.as_str()
    } else if trimmed.contains("://") {
        return None;
    } else {
        trimmed
    };
    if token.starts_with("**") && token.ends_with("**") {
        return None;
    }
    let before_symbol = token
        .strip_prefix("./")
        .unwrap_or(token)
        .split('#')
        .next()
        .unwrap_or_default();
    let mut path = before_symbol
        .match_indices(':')
        .find(|(at, _)| {
            // The rest of the token from this colon, without trailing punctuation, is all selector-shaped chunks:
            // the colon starts a line selector, malformed selectors too (`src/a.rs:12:30`, `src/a.rs:0`). A chunk
            // that is a name, as in `logs/app.2026-11-08T10:30.log:12`, makes its colon part of the name, so the cut
            // falls at the selector's own colon.
            let tail = before_symbol[*at..]
                .trim_end_matches(|c: char| c == '.' || TOKEN_TRIM.contains(&c));
            before_symbol[..*at]
                .rsplit('/')
                .next()
                .is_some_and(|name| name.contains('.'))
                && tail.strip_prefix(':').is_some_and(|chunks| {
                    chunks
                        .split(':')
                        .all(frank_fs::path_utils::looks_like_selector)
                })
        })
        .map_or(before_symbol, |(at, _)| &before_symbol[..at]);
    loop {
        let next = path.trim_matches(TOKEN_TRIM).trim_end_matches(['.', '/']);
        if next.len() == path.len() {
            break;
        }
        path = next;
    }
    (!path.is_empty() && !path.starts_with("origin/")).then(|| {
        // A file:// Target and an absolute Target name a local file: the real path is the one the checkout root
        // (`git rev-parse --show-toplevel`) hangs the tracked paths from, so a symlinked spelling matches it.
        if file_url || path.starts_with('/') {
            frank_fs::path_utils::real_path(path)
        } else {
            path.to_owned()
        }
    })
}

/// The path tokens of the `# Target` section. A backticked span is a path when it has no whitespace (a
/// span with a space is a command) and holds a `/` or a `*`, so `lanes.maxTotal` is a key, not a path.
/// A bare word is one when `bare_path_word` says so.
pub fn target_paths(text: &str) -> Vec<TargetPath> {
    target_paths_by(text, bare_path_word)
}

/// [`target_paths`] plus every bare word that starts `/` or `~/` and names a path below a directory,
/// such as `/private/tmp/ci-wt/22933`: the launch's write check judges those too.
pub fn target_paths_and_rooted(text: &str) -> Vec<TargetPath> {
    target_paths_by(text, |word| {
        let token = word.trim_matches(TOKEN_TRIM);
        let below = token.strip_prefix('~').unwrap_or(token).strip_prefix('/');
        bare_path_word(word) || below.is_some_and(|below| below.contains('/'))
    })
}

fn target_paths_by(text: &str, is_path_word: impl Fn(&str) -> bool) -> Vec<TargetPath> {
    let mut out = Vec::new();
    for section in sections(text)
        .iter()
        .filter(|section| section.name == "Target")
    {
        for line in section.body.iter().map(|body| body.text) {
            let bare = BACKTICKED.replace_all(line, " ");
            let creates = NEW_WORD.is_match(&bare);
            let spans = BACKTICKED
                .find_iter(line)
                .map(|span| span.as_str())
                .filter(|span| !span.contains(char::is_whitespace))
                .filter(|span| span.contains(['/', '*']));
            let words = bare
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|word| is_path_word(word));
            out.extend(
                spans
                    .chain(words)
                    .filter_map(path_of)
                    .map(|path| TargetPath { path, creates }),
            );
        }
    }
    out
}

/// Repeat-check targets: `target_paths` minus hot `docs/**` and the script `gate.cargoRunner` names (`cargo_runner`).
pub fn repeat_targets(text: &str, cargo_runner: &str) -> BTreeSet<String> {
    target_paths(text).into_iter().map(|t| t.path).filter(|p| !hot_target(p.as_str(), cargo_runner)).collect()
}

/// Whether a `# Target` path is a hot path the repeat overlap ignores: a `docs/` path, or the first word of
/// `gate.cargoRunner` (`cargo_runner`). An empty runner names none.
pub(super) fn hot_target(path: &str, cargo_runner: &str) -> bool {
    path.starts_with("docs/") || cargo_runner.split_whitespace().next() == Some(path)
}

/// The files tracked at the lane base. `base` names the commit they were listed from; `root` is the
/// checkout's top directory, so an absolute path under it names a tracked file.
pub struct Tracked {
    pub base: String,
    pub root: String,
    pub paths: BTreeSet<String>,
}

/// Stdout of one git call run in `cwd`, or `None` when git fails.
pub(super) fn git(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// The `origin/HEAD` ref `tracked_at` resolves: verified under its full `refs/remotes/` path and
/// handed to `ls-tree` under the same string.
const ORIGIN_HEAD: &str = "refs/remotes/origin/HEAD";

/// The lane base of the checkout at `cwd` and every path tracked there. A linked worktree (its git
/// dir differs from the common dir) reads `HEAD`; otherwise `origin/HEAD` when it resolves, else
/// `HEAD`. Nothing is fetched.
pub fn tracked_at(cwd: &Path) -> Option<Tracked> {
    let dirs = String::from_utf8(git(
        cwd,
        &[
            "rev-parse",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ],
    )?)
    .ok()?;
    let mut lines = dirs.lines();
    let (root, git_dir, common) = (lines.next()?, lines.next()?, lines.next()?);
    let base = if git_dir != common
        || git(cwd, &["rev-parse", "--verify", "-q", ORIGIN_HEAD]).is_none()
    {
        "HEAD"
    } else {
        ORIGIN_HEAD
    };
    let listing = git(
        cwd,
        &["ls-tree", "-r", "-z", "--full-tree", "--name-only", base],
    )?;
    let paths = listing
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    Some(Tracked {
        base: base.to_owned(),
        root: root.to_owned(),
        paths,
    })
}

/// `path` as the tracked files spell it: an absolute path under the checkout root (a file:// Target resolves to
/// one) loses the root, so the root itself is empty. Any other path is unchanged.
fn in_checkout<'a>(path: &'a str, tracked: &Tracked) -> &'a str {
    match path.strip_prefix(tracked.root.as_str()) {
        Some("") => "",
        Some(rest) => rest.strip_prefix('/').unwrap_or(path),
        None => path,
    }
}

/// Whether `wanted` holds for a tracked file that `path` (as `in_checkout` spells it) names: the file itself, a
/// file under that directory (every file under the root, which is empty), or a file that glob matches. An invalid
/// glob matches nothing.
fn names_tracked(path: &str, tracked: &Tracked, wanted: impl Fn(&str) -> bool) -> bool {
    if tracked.paths.contains(path) && wanted(path) {
        return true;
    }
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    if tracked
        .paths
        .range(prefix.clone()..)
        .take_while(|tracked_path| tracked_path.starts_with(&prefix))
        .any(|tracked_path| wanted(tracked_path))
    {
        return true;
    }
    if !path.contains(['*', '?', '[']) {
        return false;
    }
    Glob::new(path).is_ok_and(|glob| {
        let matcher = glob.compile_matcher();
        tracked
            .paths
            .iter()
            .any(|tracked_path| matcher.is_match(tracked_path) && wanted(tracked_path))
    })
}

/// Whether a writer's Target `path` exists at the lane base: as the checkout root, as a tracked file, as a
/// directory of tracked files, or as a glob that matches one.
fn exists(path: &str, tracked: &Tracked) -> bool {
    let path = in_checkout(path, tracked);
    path.is_empty() || names_tracked(path, tracked, |_| true)
}

/// One problem per writer Target path (not marked `(new)`) that is not at the lane base.
pub fn missing_targets(text: &str, tracked: &Tracked) -> Vec<String> {
    target_paths(text)
        .into_iter()
        .filter(|target| !target.creates && !exists(&target.path, tracked))
        .map(|target| {
            format!(
                "`# Target` names `{}`, which is not in the lane base `{}`; name a path that exists there, or write `(new)` after a path the lane creates, e.g. `- `crates/x/src/new.rs` (new)`",
                target.path, tracked.base
            )
        })
        .collect()
}

/// The repo directories an Acceptance command's path token is judged under.
const ACCEPTANCE_PATH_ROOTS: [&str; 5] = ["tools/", "crates/", "tests/", "docs/", "assets/"];

/// One problem per path a backticked Acceptance command names under a repo directory that is not at the
/// lane base. A path a `# Target` line marks `(new)`, a redirect target and an `-o`/`--output` value are
/// outputs the command makes, so they are skipped.
pub fn missing_acceptance_paths(text: &str, tracked: &Tracked) -> Vec<String> {
    let creates: BTreeSet<String> = target_paths(text)
        .into_iter()
        .filter(|target| target.creates)
        .map(|target| target.path)
        .collect();
    let mut out = Vec::new();
    for section in sections(text)
        .iter()
        .filter(|section| section.name == "Acceptance")
    {
        for line in section
            .body
            .iter()
            .filter(|line| !line.fenced && is_acceptance_line(line.raw))
        {
            for span in backtick_spans(line.text) {
                let mut previous = "";
                for token in span.split_whitespace() {
                    let output = previous.ends_with('>') || matches!(previous, "-o" | "--output");
                    previous = token;
                    if output {
                        continue;
                    }
                    let Some(path) = path_of(token) else { continue };
                    if ACCEPTANCE_PATH_ROOTS.iter().any(|root| path.starts_with(root))
                        && !creates.contains(&path)
                        && !exists(&path, tracked)
                    {
                        out.push(format!(
                            "`# Acceptance` line {} names `{}`, which is not in the lane base `{}`; name a path that exists there, or put `(new)` after it on a `# Target` line when the lane creates it, then fix the command: {}",
                            line.number, path, tracked.base, line.text
                        ));
                    }
                }
            }
        }
    }
    out
}

/// The number a lane id ends in: `lane-example` and `36885` are the same lane, so a `touches-again`
/// or `supersedes` line reads either form.
pub(super) fn lane_number(id: &str) -> String {
    id.chars()
        .rev()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

/// The lanes a launch in `repo` is weighed against: write lanes of the last `REPEAT_WINDOW_DAYS` days that are running, READY or landed in `repo`, with goal and `# Target` paths. Also returns the included, absent and dormant transcripts, and `watch`, the stamps of the incomplete running lanes the fill is cached against. A running lane's transcript stamp, taken before the read, goes into `watch`; a running row with no transcript path has none. Settled exclusions cache faithfully, guarded by the absent check.
pub(super) fn known_lanes_uncached(
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    repo: &Path,
    now_ms: i64,
) -> std::io::Result<(
    Vec<KnownLane>,
    Vec<PathBuf>,
    Vec<PathBuf>,
    Vec<(PathBuf, SystemTime)>,
    Vec<(PathBuf, DormantFingerprint)>,
)> {
    let window = now_ms - REPEAT_WINDOW_DAYS * 86_400_000;
    let mut watch: Vec<(PathBuf, DormantFingerprint)> = Vec::new();
    let mut newest: BTreeMap<String, LaneRecord> = BTreeMap::new();
    for record in lanes_tsv_records_since(agent_dir, settings, window) {
        newest.insert(record.id.clone(), record);
    }
    // No record with a branch or head to compare: empty result, no git probe.
    let mut pending: Vec<LaneRecord> = Vec::new();
    for record in newest.into_values() {
        if record.write {
            pending.push(record);
        }
    }
    if pending.iter().all(|record| {
        record.branch.as_deref().is_none_or(str::is_empty)
            && record.head.as_deref().is_none_or(str::is_empty)
    }) {
        return Ok((Vec::new(), Vec::new(), Vec::new(), Vec::new(), watch));
    }
    // No answer from `rev-parse --git-dir` and no `.git` entry is a plain checkout (git errors become empty sets); an
    // unreadable `.git` entry is a broken repository, so `branches_at` runs and its error propagates.
    let git_dir = git(repo, &["rev-parse", "--git-dir"]);
    let plain = git_dir.is_none() && dot_git_missing(repo);
    let branches = match branches_at(repo) {
        Err(_) if plain => BTreeSet::new(),
        other => other?,
    };
    let heads: Vec<String> = pending.iter().filter_map(|record| record.head.clone()).collect();
    let commits = match commits_at(repo, &heads) {
        Err(_) if plain => BTreeSet::new(),
        other => other?,
    };
    let mut absent_transcripts: Vec<PathBuf> = Vec::new();
    let mut dormant_transcripts: Vec<(PathBuf, SystemTime)> = Vec::new();
    let mut recent: Vec<(LaneAim, LaneRecord, i64, String, Option<(PathBuf, DormantFingerprint)>)> =
        Vec::new();
    for record in pending {
        let Some(aim) = aim_of(&record) else {
            continue;
        };
        // Stamped before the transcript is stat'ed or read, so a write landing after this point moves the stamp.
        let stamp = running_stamp(aim, &record);
        let Some(started_ms) = lane_started_ms(&record) else {
            // A running lane of this repo whose transcript path names no file yet is watched: its stamp is (0, None), and the
            // file's appearance moves it. A transcriptless row has no stamp and stays unwatched; the fingerprint covers it.
            let belongs = record_belongs(&record, &branches, &commits);
            watch_stamp(&mut watch, stamp.filter(|_| belongs)); // only this repo's lanes gate the cache
            if aim != LaneAim::Running
                && let Some(transcript) = record.transcript.as_deref().filter(|path| !path.is_empty())
            {
                absent_transcripts.push(PathBuf::from(transcript));
            }
            continue;
        };
        if started_ms < window {
            if aim == LaneAim::Running && let Some(transcript) = record.transcript.as_deref().filter(|path| !path.is_empty()) && let Ok(mtime) = std::fs::metadata(transcript).and_then(|meta| meta.modified()) { dormant_transcripts.push((PathBuf::from(transcript), mtime)); }
            continue;
        }
        // No brief, no goal and no targets: the lane is skipped below, never matched on its label.
        let brief = record.transcript.as_deref().map(Path::new).and_then(lane_brief).unwrap_or_default();
        recent.push((aim, record, started_ms, brief, stamp));
    }
    if recent.is_empty() {
        return Ok((Vec::new(), Vec::new(), absent_transcripts, dormant_transcripts, watch));
    }
    if branches.is_empty() && git_dir.is_none() {
        return Ok((Vec::new(), Vec::new(), absent_transcripts, dormant_transcripts, watch));
    }
    let landed = match landed_commits_at(repo, &frank_settings::land::trunk_ref(settings), now_ms) {
        Err(_) if plain => BTreeSet::new(),
        other => other?,
    };
    let mut out = Vec::new();
    let mut cached_transcripts: Vec<PathBuf> = Vec::new();
    for (aim, record, started_ms, brief, stamp) in recent {
        let in_repo = record_belongs(&record, &branches, &commits);
        if !in_repo {
            continue;
        }
        let was_running = aim == LaneAim::Running;
        let aim = match aim {
            LaneAim::Ready
                if record
                    .head
                    .as_deref()
                    .is_some_and(|head| landed.iter().any(|commit| same_sha(commit, head))) =>
            {
                LaneAim::Landed
            }
            other => other,
        };
        let goal = goal_of(&brief);
        let targets = target_paths(&brief).into_iter().map(|t| t.path).collect::<BTreeSet<_>>();
        if goal.is_empty() && targets.is_empty() {
            // `was_running` is the pre-upgrade aim: a Ready lane upgraded to Landed
            // above is settled and stable, so only a running lane in the brief gap
            // makes the fill incomplete.
            if was_running {
                watch_stamp(&mut watch, stamp);
            }
            continue;
        }
        if let Some(transcript) = record.transcript.as_deref().filter(|path| !path.is_empty()) {
            cached_transcripts.push(PathBuf::from(transcript));
        }
        out.push(KnownLane {
            id: record.id,
            parent: record.parent,
            seat: record.seat,
            state: record.state.unwrap_or_default(),
            branch: record.branch,
            head: record.head,
            aim,
            goal,
            targets,
            started_ms,
        });
    }
    out.sort_by_key(|lane| lane.started_ms);
    Ok((out, cached_transcripts, absent_transcripts, dormant_transcripts, watch))
}

/// The stamp of a running lane's transcript, read before the transcript is.
fn running_stamp(aim: LaneAim, record: &LaneRecord) -> Option<(PathBuf, DormantFingerprint)> {
    let path = record.transcript.as_deref().filter(|path| !path.is_empty())?;
    (aim == LaneAim::Running).then(|| (PathBuf::from(path), dormant_stamp(Path::new(path))))
}

/// Adds a running lane's transcript stamp to the fill's watch list; a `None` stamp (no transcript path) adds nothing.
fn watch_stamp(watch: &mut Vec<(PathBuf, DormantFingerprint)>, stamp: Option<(PathBuf, DormantFingerprint)>) {
    watch.extend(stamp);
}

/// The repeat-launch refusals for the writer items of one call: one line per item that rebuilds a lane of the last `REPEAT_WINDOW_DAYS` days that is running, READY or landed in its repository.
/// `texts` and `dirs` are parallel to `items` (brief text with scope, and child dir). A read-only item is never weighed; `touches-again lane-N` (or `supersedes lane-N`) skips that lane.
pub(super) fn repeat_problems(
    items: &[TaskItem],
    texts: &[(Scope, String)],
    dirs: &[PathBuf],
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    owner: Option<&str>,
    unit_caller: bool,
) -> Vec<String> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX));
    let mut known: HashMap<PathBuf, std::io::Result<Vec<KnownLane>>> = HashMap::new();
    let cargo_runner = &settings.get::<frank_settings::gate::GateSettings>().cargo_runner;
    let mut found = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some((scope, text)) = texts.get(index) else {
            continue;
        };
        if *scope != Scope::Writer {
            continue;
        }
        let Some(dir) = dirs.get(index).cloned() else {
            continue;
        };
        let lanes = known.entry(dir.clone()).or_insert_with(|| {
            known_lanes(agent_dir, settings, &dir, now_ms)
        });
        let lanes = match lanes {
            Ok(lanes) => lanes,
            Err(error) => {
                found.push(format!("task item {} ({}): writer dispatch repository check failed: {error}", index + 1, label_of(item)));
                continue;
            }
        };
        if lanes.is_empty() {
            continue;
        }
        let goal = match goal_of(text) {
            goal if goal.is_empty() => item.goal.clone().unwrap_or_default(),
            goal => goal,
        };
        let targets = repeat_targets(text, cargo_runner);
        let launch = Launch {
            goal: &goal,
            text,
            targets: &targets,
            owner,
            unit_caller,
            cargo_runner,
        };
        if let Some(line) = repeat_refusal(&launch, lanes) {
            found.push(format!("task item {} ({}): {line}", index + 1, label_of(item)));
        }
    }
    found
}

