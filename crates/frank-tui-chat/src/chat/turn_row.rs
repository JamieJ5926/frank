//! The turn rows under the transcript: one row per closed turn whose closing entry the window shows.

use ratatui::{Frame, layout::Rect, text::Line, widgets::Paragraph};

use super::footer_text;
use super::model::{Entry, TurnLine};
use super::transcript::{self, EntrySpan};

/// The turn rows take the bottom rows of the transcript area, below the window: one row each for
/// the closed turns whose closing entry the window shows, with one blank row between neighbours.
/// Classic draws none. The window only shrinks as rows are taken, so the count settles after one
/// more layout and never grows back.
pub(super) fn lay<'a>(
    bar: bool,
    redesign: bool,
    turn_lines: &'a [(usize, TurnLine)],
    transcript_height: u16,
    layout: impl Fn(bool, u16) -> (Rect, transcript::Window),
) -> (Rect, transcript::Window, u16, Vec<&'a (usize, TurnLine)>) {
    let (mut text_area, mut window) = layout(bar, 0);
    if !redesign {
        return (text_area, window, 0u16, Vec::new());
    }
    let mut turn_h = 0u16;
    let mut turns = window_turn_lines(turn_lines, &window.spans);
    loop {
        let want = u16::try_from(turn_rows(turns.len()))
            .unwrap_or(u16::MAX)
            .min(transcript_height);
        if want <= turn_h {
            break;
        }
        turn_h = want;
        (text_area, window) = layout(bar, turn_h);
        turns = window_turn_lines(turn_lines, &window.spans);
    }
    turns.truncate(usize::from(turn_h).div_ceil(2));
    (text_area, window, turn_h, turns)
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

/// Rows that `turns` footers take: one each, with one blank row between neighbours.
fn turn_rows(turns: usize) -> usize {
    (2 * turns).saturating_sub(1)
}

/// Draws the turn rows in the bottom rows of `transcript_area`, below the window.
pub(super) fn paint(
    frame: &mut Frame<'_>,
    turns: &[&(usize, TurnLine)],
    text_area: Rect,
    transcript_area: Rect,
    turn_h: u16,
) {
    if turn_h > 0 {
        let mut lines: Vec<Line<'static>> = Vec::with_capacity(turn_rows(turns.len()));
        for (index, (_, line)) in turns.iter().enumerate() {
            if index > 0 {
                lines.push(Line::raw(""));
            }
            lines.push(Line::raw(footer_text::turn_text(
                &line.time,
                &line.model,
                line.effort.as_deref(),
                line.secs,
                line.tokens,
                line.cache_percent,
            )));
        }
        let rows = u16::try_from(lines.len()).unwrap_or(0);
        let turn_area = Rect {
            x: text_area.x,
            y: transcript_area.bottom() - turn_h,
            width: text_area.width,
            height: rows,
        };
        frame.render_widget(Paragraph::new(lines), turn_area);
    }
}

/// The closed turns whose closing entry the window shows, in the slice's row order.
fn window_turn_lines<'a>(
    turn_lines: &'a [(usize, TurnLine)],
    spans: &[EntrySpan],
) -> Vec<&'a (usize, TurnLine)> {
    turn_lines
        .iter()
        .filter(|(row, _)| spans.iter().any(|span| span.entry == *row))
        .collect()
}
