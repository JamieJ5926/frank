//! The `metric:` line a strict writer's brief carries (`strict_brief`): a metric id with `up` or `down`, or `metric: none`
//! with an observable. A plain writer's brief carries no metric line.

use std::sync::LazyLock;

use regex::Regex;

/// The label a writer brief's metric line opens with.
const METRIC_LABEL: &str = "metric:";
/// Words the observable after `metric: none` needs at least: a bare `none` says nothing about what a landing should move.
const MIN_METRIC_OBSERVABLE_WORDS: usize = 3;
/// `metric: <id> up` or `metric: <id> down`: a dotted id, then the direction, and no other text.
static METRIC_ID_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^metric:\s+[A-Za-z0-9_./:-]*\.[A-Za-z0-9_./:-]*\s+(?:up|down)$")
        .expect("static pattern is valid")
});
/// `metric: none` with the observable after it, if any.
static METRIC_NONE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^metric:\s+none(?:\s+(.*))?$").expect("static pattern is valid"));

/// The `metric:` problems of a writer's brief: the line is missing, is neither form, or is `metric: none` with an
/// observable shorter than `MIN_METRIC_OBSERVABLE_WORDS` words.
pub(super) fn metric_problems(text: &str, metric_list: &str) -> Vec<String> {
    // `metric_list` is `task.metricList`: the command the refusal names to list the ids; empty names none.
    let list = if metric_list.is_empty() {
        String::new()
    } else {
        format!("; list the ids with `{metric_list}`")
    };
    let forms = format!(
        "write `metric: cap.daemon_cpu_idle down` (a metric id, then `up` or `down`) or `metric: none the repro exits 0 before and after` (no metric, then an observable){list}"
    );
    let Some((index, line)) = text
        .lines()
        .enumerate()
        .map(|(index, line)| (index, line.trim()))
        .find(|(_, line)| line.starts_with(METRIC_LABEL))
    else {
        return vec![format!(
            "`metric:` line is missing; a writer's brief names the number its landing moves: {forms}"
        )];
    };
    if METRIC_ID_LINE.is_match(line) {
        return Vec::new();
    }
    if let Some(captures) = METRIC_NONE_LINE.captures(line) {
        let observable = captures.get(1).map_or("", |m| m.as_str());
        if observable.split_whitespace().count() >= MIN_METRIC_OBSERVABLE_WORDS {
            return Vec::new();
        }
        return vec![format!(
            "line {}: `metric: none` needs an observable of at least {MIN_METRIC_OBSERVABLE_WORDS} words after it: {line}; {forms}",
            index + 1
        )];
    }
    vec![format!(
        "line {}: the `metric:` line is neither form: {line}; {forms}",
        index + 1
    )]
}
