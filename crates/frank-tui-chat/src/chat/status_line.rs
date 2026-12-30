//! The status row's line: the busy row while a turn runs, otherwise the hint.

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use frank_fmt::spark::sparkline;
use frank_fmt::text::fill;
use frank_tui::keybindings::{get_keybindings, key_text};
use frank_tui::utils::visible_width;

use super::footer::{LiveRow, elapsed_text};
use super::footer_text::rate_text;
use super::{Busy, BusyPhase, Look, select_list};

/// The status row's line: the busy row while a turn runs, otherwise the hint (the quit
/// confirmation). While a turn runs, a hint replaces the label, the seconds and the interrupt
/// hint. The spinner has its own colour; the rest is cut to the row's width with an ellipsis, so
/// a long theme label never runs under the frame's edge. The live figures that do not fit after it
/// are dropped whole.
pub(super) fn status_line(
    busy: Option<Busy<'_>>,
    hint: Option<&str>,
    look: &Look,
    width: u16,
) -> Option<Line<'static>> {
    status_row(busy, hint, look, width, None, false, true)
}

/// The status line with the last reply's decode rate, drawn while a reply streams. Under
/// `look.redesign` the busy row draws the braille spinner, the state word, the time and the live figures,
/// then flushes the interrupt cue (`esc twice to interrupt` by default) and the newest-message cue
/// (`ctrl+end latest` by default) to the right; the classic row ignores the rate.
pub(super) fn status_line_with(
    busy: Option<Busy<'_>>,
    hint: Option<&str>,
    look: &Look,
    width: u16,
    decode_tps: Option<f64>,
    interrupts: bool,
) -> Option<Line<'static>> {
    status_row(busy, hint, look, width, decode_tps, true, interrupts)
}

fn status_row(
    busy: Option<Busy<'_>>,
    hint: Option<&str>,
    look: &Look,
    width: u16,
    decode_tps: Option<f64>,
    flush_right: bool,
    interrupts: bool,
) -> Option<Line<'static>> {
    let width = usize::from(width);
    let colour = |index: u8| Style::default().fg(Color::Indexed(index));
    let Some(busy) = busy else {
        return hint.map(|hint| {
            // A row too narrow for every key hint drops whole hints from the end. The ellipsis cut is
            // left for a first hint wider than the row and for a theme with an empty separator.
            let separator = look.theme.key_hint_separator.as_str();
            let fitting = if separator.is_empty() || visible_width(hint) <= width {
                hint
            } else {
                hint.rmatch_indices(separator)
                    .map(|(end, _)| &hint[..end])
                    .find(|head| visible_width(head) <= width)
                    .unwrap_or(hint)
            };
            Line::styled(
                select_list::cut(fitting, width, "…"),
                colour(look.theme.thinking),
            )
        });
    };
    let phase_spinner = look.busy_spinners.for_phase(busy.phase);
    let spinner = phase_spinner
        .frames
        .get(busy.frame)
        .map_or("", String::as_str);
    let label = match busy.phase {
        BusyPhase::Thinking => &look.theme.busy_label,
        BusyPhase::Replying => &look.theme.busy_reply_label,
        BusyPhase::Tool => &look.theme.busy_tool_label,
        BusyPhase::Retry => &look.theme.busy_retry_label,
        BusyPhase::Compacting => &look.theme.busy_compact_label,
        BusyPhase::Reattaching => &look.theme.busy_reattach_label,
    };
    if hint.is_none() && look.redesign {
        let busy_style = colour(look.theme.busy_colour);
        let notice_style = colour(look.theme.notice);
        let accent_style = colour(look.theme.focus_accent);
        let mut left = vec![
            Span::styled(format!("{spinner} "), colour(phase_spinner.colour)),
            Span::styled(label.clone(), busy_style),
            Span::styled(" · ", notice_style),
            Span::styled(elapsed_text(busy.elapsed_secs, &look.footer), busy_style),
        ];
        // The bound `app.interrupt` key, with Escape written `esc`; unbound draws no interrupt cue.
        // No cue either when `interrupts` is false because the key does something else in this view.
        let interrupt = get_keybindings()
            .get_keys("app.interrupt")
            .first()
            .filter(|_| interrupts)
            .map(|key| match key_text(key).as_str() {
                "escape" => "esc".to_owned(),
                key => key.to_owned(),
            });
        // `stops_reply` is the interrupt key's own test; it already excludes a reattach and a side question.
        let word = if look.interrupt_twice && busy.stops_reply {
            " twice to interrupt"
        } else {
            " interrupt"
        };
        let mut cues: Vec<_> = interrupt
            .map(|key| key_hint(key, word, accent_style, notice_style))
            .into_iter()
            .collect();
        let width_of = |spans: &[Span<'static>]| -> usize {
            spans.iter().map(|span| visible_width(&span.content)).sum()
        };
        // The figures leave room for the interrupt cue and a space before it; the newest-message cue
        // yields to them.
        let interrupt_width = cues.first().map_or(0, |cue| 1 + width_of(cue));
        let rate = live_rate(busy.live)
            .map(|rate| rate as f64)
            .or(decode_tps.filter(|_| busy.phase == BusyPhase::Replying))
            .map(|rate| rate_text(rate, &look.footer));
        let room = width.saturating_sub(width_of(&left) + interrupt_width);
        for (separator, figure) in figures(busy.live, rate, look, room) {
            left.push(Span::styled(separator, notice_style));
            left.push(Span::styled(figure, busy_style));
        }
        // The bound `app.chat.scrollBottom` key, which goes to the newest message; unbound draws no cue.
        if let Some(key) = get_keybindings().get_keys("app.chat.scrollBottom").first() {
            cues.push(key_hint(
                key_text(key),
                " latest",
                accent_style,
                notice_style,
            ));
        }
        let sep_width = visible_width(" · ");
        let cues_width = |cues: &[Vec<Span<'static>>]| -> usize {
            cues.iter().map(|cue| width_of(cue)).sum::<usize>()
                + sep_width * cues.len().saturating_sub(1)
        };
        let left_width = width_of(&left);
        if !flush_right {
            let mut spans = left;
            for (index, cue) in cues.into_iter().enumerate() {
                spans.push(Span::styled(
                    if index == 0 { "  " } else { " · " },
                    notice_style,
                ));
                spans.extend(cue);
            }
            return Some(Line::from(spans));
        }
        while !cues.is_empty() && left_width + 1 + cues_width(&cues) > width {
            cues.pop();
        }
        if cues.is_empty() {
            return Some(Line::from(clip_spans(left, width)));
        }
        let mut spans = left;
        spans.push(Span::raw(
            " ".repeat(width - left_width - cues_width(&cues)),
        ));
        for (index, cue) in cues.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" · ", notice_style));
            }
            spans.extend(cue);
        }
        return Some(Line::from(spans));
    }
    let mut rest = match hint {
        Some(hint) => format!(" {hint}"),
        None => format!(" {label} {}s", busy.elapsed_secs),
    };
    if hint.is_none() && !busy.hint.is_empty() {
        rest.push(' ');
        rest.push_str(busy.hint);
    }
    let room = width.saturating_sub(visible_width(spinner));
    let mut rest = select_list::cut(&rest, room, "…");
    if hint.is_none() {
        let rate = live_rate(busy.live).map(|rate| rate.to_string());
        let room = room.saturating_sub(visible_width(&rest));
        for (separator, figure) in figures(busy.live, rate, look, room) {
            rest.push_str(separator);
            rest.push_str(&figure);
        }
    }
    Some(Line::from(vec![
        Span::styled(spinner.to_owned(), colour(phase_spinner.colour)),
        Span::styled(rest, colour(look.theme.busy_colour)),
    ]))
}

/// The current rate of the reply that streams, in tokens per second.
fn live_rate(live: Option<&LiveRow>) -> Option<u64> {
    match live {
        Some(LiveRow::Reply { rates, .. }) => rates.last().copied(),
        _ => None,
    }
}

/// The figures that fit whole in `room` columns, each after its separator. The last goes first: the
/// graph, then the rate, then the count; on a lane wait the tokens, then the lanes.
fn figures(
    live: Option<&LiveRow>,
    rate: Option<String>,
    look: &Look,
    room: usize,
) -> Vec<(&'static str, String)> {
    let mut figures = Vec::new();
    match live {
        Some(LiveRow::Lanes { running, tokens }) => {
            let noun = if *running == 1 { "lane" } else { "lanes" };
            figures.push((" · ", format!("{running} {noun} running")));
            if let Some(tokens) = tokens {
                figures.push((" · ", format!("{tokens} tokens")));
            }
        }
        Some(LiveRow::Reply {
            tokens, estimated, ..
        }) => {
            let mark = if *estimated { "~" } else { "" };
            figures.push((" · ", format!("{mark}{tokens} tokens")));
        }
        None => {}
    }
    if let Some(rate) = rate {
        figures.push((
            " · ",
            fill(&look.theme.footer.decode_rate_format, &[("value", &rate)]),
        ));
    }
    if let Some(LiveRow::Reply { rates, .. }) = live
        && !rates.is_empty()
    {
        figures.push((" ", sparkline(rates)));
    }
    let mut used = 0;
    let fitting = figures
        .iter()
        .take_while(|(separator, figure)| {
            used += visible_width(separator) + visible_width(figure);
            used <= room
        })
        .count();
    figures.truncate(fitting);
    figures
}

/// A key hint with its key drawn in `key_style` and the word after it in `word_style`.
fn key_hint(
    key: String,
    word: &'static str,
    key_style: Style,
    word_style: Style,
) -> Vec<Span<'static>> {
    vec![Span::styled(key, key_style), Span::styled(word, word_style)]
}

/// Cuts styled spans to `width` columns, ending a cut span in an ellipsis.
fn clip_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|span| visible_width(&span.content)).sum();
    if total <= width {
        return spans;
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= width {
            break;
        }
        let span_width = visible_width(&span.content);
        if used + span_width <= width {
            out.push(span);
            used += span_width;
            continue;
        }
        let rest = width - used;
        let text = select_list::cut(&span.content, rest, "…");
        if !text.is_empty() {
            out.push(Span::styled(text, span.style));
        }
        break;
    }
    out
}
