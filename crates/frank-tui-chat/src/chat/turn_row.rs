//! The turn rows in the redesign transcript: one stats row per closed turn, directly under its closing entry.

use ratatui::text::Line;

use super::footer_text;
use super::model::{Entry, TurnLine};

/// The stats row of each closed turn, by its closing entry, sorted by that entry. The transcript
/// counts each one as a row of its entry, so it scrolls, selects and copies with that reply. Classic
/// draws none.
pub(super) fn stats(redesign: bool, turn_lines: &[(usize, TurnLine)]) -> Vec<(usize, Line<'static>)> {
    if !redesign {
        return Vec::new();
    }
    let mut stats: Vec<(usize, Line<'static>)> = turn_lines
        .iter()
        .map(|(entry, line)| {
            let text = footer_text::turn_text(
                &line.time,
                &line.model,
                line.effort.as_deref(),
                line.secs,
                line.tokens,
                line.cache_percent,
            );
            (*entry, Line::raw(text))
        })
        .collect();
    stats.sort_by_key(|(entry, _)| *entry);
    stats
}

/// The newest message the user typed that Frank answered, and the answer's entry: `(asked, answer)`.
/// `None` unless a reply with text, which Escape did not cut, came after that message as a closed
/// turn, and a later reply sits after that answer. `asked` skips the rows Frank wrote (`harness`),
/// which draw as user rows too.
pub(super) fn buried_answer(entries: &[Entry], turns: &[(usize, TurnLine)]) -> Option<(usize, usize)> {
    let asked = entries.iter().enumerate().rev().find_map(|(index, entry)| {
        matches!(entry, Entry::User { harness: false, .. }).then_some(index)
    })?;
    let answer = turns
        .iter()
        .map(|(row, _)| *row)
        .find(|row| *row > asked)?;
    // A user row between his message and the reply is a later round's prompt (a loop run or a plan),
    // so the reply answers that round, not his message: a failed prompt has no reply of its own.
    if entries[asked + 1..answer]
        .iter()
        .any(|entry| matches!(entry, Entry::User { .. }))
    {
        return None;
    }
    let Entry::Assistant {
        text,
        interrupted: false,
        ..
    } = entries.get(answer)?
    else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    entries[answer + 1..]
        .iter()
        .any(|entry| matches!(entry, Entry::Assistant { .. }))
        .then_some((asked, answer))
}
