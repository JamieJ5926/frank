//! The running counts the panel headers draw. The host publishes the daemon's tally with [`set_running`]; Home's RUNNING
//! heading and both Agents headers read it at each paint and count no running lane themselves, so they always agree.
//! The one layout of those headers is here too: each says everything at every width, on as many rows as its parts need.

use std::sync::{Mutex, PoisonError};

use ratatui::text::Line;

use crate::ui::kit::{cell_width, wrap};
use crate::ui::tabs::agents::machines_text;

/// The daemon's tally: the lanes running now, and those that finished and failed since local midnight.
#[derive(Clone, Debug, Default)]
pub struct RunningView {
    pub count: frank_fmt::Running,
    pub finished_today: usize,
    pub failed_today: usize,
}

static VIEW: Mutex<Option<RunningView>> = Mutex::new(None);

/// Replaces the published tally. `None` is a lost daemon, or one that sends none: the headers draw `-`, never a false
/// zero.
pub fn set_running(view: Option<RunningView>) {
    *VIEW.lock().unwrap_or_else(PoisonError::into_inner) = view;
}

/// The tally the host last published.
pub fn running() -> Option<RunningView> {
    VIEW.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// What a piece of a header says. Each design gives every tone its own colour.
#[derive(Clone, Copy)]
pub(crate) enum Tone {
    Dot,
    Count,
    Waiting,
    Dim,
    Done,
    Failed,
}

pub(crate) type Part = (Tone, String);

/// Parts that stay together on one row, behind the gap that sets them off from the piece before them on it.
type Piece = (&'static str, Vec<Part>);

/// The gap between two pieces, and the indent of a header's later rows. Machines are set off by ` · ` instead.
const GAP: &str = "  ";

/// Where a piece wider than a row breaks: between its clauses, then its counts, then its words.
const BREAKS: [&str; 3] = [" · ", GAP, " "];

/// The Agents header's rows in `width` cells: `● 1 lead · 33 units · 37 workers running · 59 here  12 waiting`, then
/// `scope`, then the `settled` and failed counts as one piece. With no tally it opens with `● - running`.
pub(crate) fn agents_lines(scope: Option<String>, settled: Vec<Part>, width: usize) -> Vec<Vec<Part>> {
    let view = running();
    let lead = |words: bool| {
        let Some(view) = &view else {
            return vec![(Tone::Dot, "● ".to_owned()), (Tone::Count, "- running".to_owned())];
        };
        let count = if words { view.count.words() } else { view.count.short() };
        if view.count.total() == 0 {
            // The Agents header names its own rows, unlike the shared `nothing running` footer words.
            let count = if words { "no agents running".to_owned() } else { count };
            return vec![(Tone::Count, count)];
        }
        let count = if words { format!("{count} running") } else { count };
        vec![(Tone::Dot, "● ".to_owned()), (Tone::Count, count)]
    };
    let mut rest: Vec<Vec<Part>> = scope.into_iter().map(|scope| vec![(Tone::Dim, scope)]).collect();
    if !settled.is_empty() {
        rest.push(settled);
    }
    lay_out(view.as_ref(), lead, rest, 0, width)
}

/// Home's RUNNING heading in rows of `width` cells, the first after its title's `title` cells: `1 lead · 33 units · 37
/// workers · 59 here  12 waiting  4454 finished · 59 failed today`; `-` with no tally. The tally counts lanes alone, so
/// with no lane running and `jobs` background commands it opens with `N jobs running`.
pub(crate) fn home_lines(title: usize, width: usize, jobs: usize) -> Vec<Vec<Part>> {
    let view = running();
    let lead = |words: bool| {
        let count = view.as_ref().map(|view| match view.count.total() {
            0 if jobs > 0 => format!("{jobs} job{} running", if jobs == 1 { "" } else { "s" }),
            _ if words => view.count.words(),
            _ => view.count.short(),
        });
        vec![(Tone::Count, count.unwrap_or_else(|| "-".to_owned()))]
    };
    let today = view.as_ref().map(|view| {
        let failed = if view.failed_today > 0 { Tone::Failed } else { Tone::Dim };
        vec![
            (Tone::Done, format!("{} finished", view.finished_today)),
            (Tone::Dim, " · ".to_owned()),
            (failed, format!("{} failed today", view.failed_today)),
        ]
    });
    lay_out(view.as_ref(), lead, today.into_iter().collect(), title, width)
}

/// A header's rows, at least one, the first starting `title` cells in. When everything fits it, that row holds it all:
/// the counts (`lead`, in words when true), the machines, the waiting count, then `rest`. Else it holds the counts and
/// the waiting count, in letters when the words are too wide, and the other pieces follow in the same order on rows
/// indented by `GAP`, broken between two pieces, or inside one only when it is wider than a row (`wrapped`). Counts too
/// wide for the first row even in letters leave it empty and open the rows below.
fn lay_out(
    view: Option<&RunningView>,
    lead: impl Fn(bool) -> Vec<Part>,
    rest: Vec<Vec<Part>>,
    title: usize,
    width: usize,
) -> Vec<Vec<Part>> {
    let room = width.saturating_sub(title);
    let machines: Vec<Piece> = view
        .map(|view| machines_text(&view.count))
        .unwrap_or_default()
        .split(" · ")
        .filter(|machine| !machine.is_empty())
        .map(|machine| (" · ", vec![(Tone::Dim, machine.to_owned())]))
        .collect();
    let waiting: Vec<Piece> = view
        .map(|view| view.count.waiting)
        .filter(|waiting| *waiting > 0)
        .map(|waiting| (GAP, vec![(Tone::Waiting, format!("{waiting} waiting"))]))
        .into_iter()
        .collect();
    let rest: Vec<Piece> = rest.into_iter().map(|parts| (GAP, parts)).collect();

    let whole = join(lead(true), &[&machines[..], &waiting, &rest].concat());
    if cells(&whole) <= room {
        return vec![whole];
    }
    let words = join(lead(true), &waiting);
    let letters = join(lead(false), &waiting);
    let (first, below) = if cells(&words) <= room {
        (words, [machines, rest].concat())
    } else if cells(&letters) <= room {
        (letters, [machines, rest].concat())
    } else if cells(&lead(false)) <= room {
        (lead(false), [machines, waiting, rest].concat())
    } else {
        (Vec::new(), [vec![(GAP, lead(false))], machines, waiting, rest].concat())
    };
    let inner = width.saturating_sub(cell_width(GAP));
    let mut rows = vec![first];
    for (gap, parts) in below {
        match rows[1..].last_mut().filter(|row| cells(row) + cell_width(gap) + cells(&parts) <= width) {
            Some(row) => {
                row.push((Tone::Dim, gap.to_owned()));
                row.extend(parts);
            }
            None => {
                let split = wrapped(parts, inner, &BREAKS);
                rows.extend(split.into_iter().map(|row| join(Vec::new(), &[(GAP, row)])));
            }
        }
    }
    rows
}

/// `parts` in rows of `width` cells: whole when they fit one, else broken at the first of `breaks`, with a stretch
/// still too wide broken at the next one. Only a word wider than `width` is cut, and its rest goes on.
fn wrapped(parts: Vec<Part>, width: usize, breaks: &[&'static str]) -> Vec<Vec<Part>> {
    if cells(&parts) <= width {
        return vec![parts];
    }
    let Some((&gap, finer)) = breaks.split_first() else {
        let cut = |(tone, word): Part| {
            wrap(Line::from(word), width, width, 0).into_iter().map(move |row| vec![(tone, row.to_string())])
        };
        return parts.into_iter().flat_map(cut).collect();
    };
    let mut stretches: Vec<Vec<Part>> = vec![Vec::new()];
    for (tone, text) in parts {
        for (at, piece) in text.split(gap).enumerate() {
            if at > 0 {
                stretches.push(Vec::new());
            }
            if let Some(stretch) = stretches.last_mut().filter(|_| !piece.is_empty()) {
                stretch.push((tone, piece.to_owned()));
            }
        }
    }
    let mut rows: Vec<Vec<Part>> = Vec::new();
    for stretch in stretches.into_iter().filter(|stretch| !stretch.is_empty()) {
        match rows.last_mut().filter(|row| cells(row) + cell_width(gap) + cells(&stretch) <= width) {
            Some(row) => {
                row.push((Tone::Dim, gap.to_owned()));
                row.extend(stretch);
            }
            None => rows.extend(wrapped(stretch, width, finer)),
        }
    }
    rows
}

/// `row` with `pieces` after it, each behind its gap.
fn join(mut row: Vec<Part>, pieces: &[Piece]) -> Vec<Part> {
    for (gap, parts) in pieces {
        row.push((Tone::Dim, (*gap).to_owned()));
        row.extend_from_slice(parts);
    }
    row
}

/// The cells `row` takes.
fn cells(row: &[Part]) -> usize {
    row.iter().map(|(_, text)| cell_width(text)).sum()
}
