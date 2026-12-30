//! The report-opener predicates: which first line marks a lane's text as a delivered report.

/// The opener a code lane may also end on, in any letter case, as the yield gate's `code_shape` accepts it.
pub(super) const ALREADY_FIXED: &str = "ALREADY-FIXED";

/// The words a delivered report's first line opens with.
pub(super) const OPENERS: [&str; 4] = ["READY", "ROUTINE", "BLOCKED", ALREADY_FIXED];

/// Whether `text`'s first line opens a delivered report: `READY`, `ROUTINE`, `BLOCKED` or `ALREADY-FIXED`.
pub fn opens_report(text: &str) -> bool {
    let Some(line) = text.trim_start().lines().next() else {
        return false;
    };
    OPENERS.iter().any(|word| opens_with(line, word))
}

/// Whether an accepted yield's submitted `text` opens a report: its first word is an opener by the rule
/// the yield tool reads it with (`frank_archive::claim_check::opener_word` and `landing_sha`; that crate
/// depends on this one), so any letter case and a leading `**` count.
pub fn opens_submitted_report(text: &str) -> bool {
    let Some(word) = text.split_whitespace().next() else {
        return false;
    };
    let word = word
        .trim_start_matches("**")
        .trim_end_matches("**")
        .trim_end_matches(|c: char| !c.is_alphanumeric());
    OPENERS.iter().any(|opener| word.eq_ignore_ascii_case(opener))
}

/// The yield's report, else its text, when either opens with a report word.
pub(super) fn first_opener(yielded: Option<String>, text: Option<String>) -> Option<String> {
    yielded
        .filter(|report| opens_report(report))
        .or_else(|| text.filter(|text| opens_report(text)))
}

/// Whether `text`'s first line opens `ALREADY-FIXED`, in any letter case.
pub(super) fn opens_already_fixed(text: &str) -> bool {
    text.trim_start()
        .lines()
        .next()
        .is_some_and(|line| opens_with(line, ALREADY_FIXED))
}

/// Whether `line` opens with the opener `word` as a whole word. `ALREADY-FIXED` matches in any letter
/// case, the spelling the code-lane gate accepts; this reader cannot tell a code lane, and a non-code
/// lane's lowercase attempt is refused by that gate, so `delivered_in` skips it as a refused reply.
pub(super) fn opens_with(line: &str, word: &str) -> bool {
    let Some(head) = line.get(..word.len()) else {
        return false;
    };
    let spelled = head == word || (word == ALREADY_FIXED && head.eq_ignore_ascii_case(word));
    let rest = &line[word.len()..];
    spelled
        && (rest.is_empty()
            || !rest
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
}
