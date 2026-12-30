//! The top bar: the segments of `TopbarLook::segments` drawn above the transcript as pills, a strip
//! or bars. Each segment's text comes from `footer::segment_text`; this file colours the modules and
//! lays them out.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::footer::{FooterData, Segment, UsageBar, context_over, segment_text, tab_texts};
use super::look::{Look, TopbarStyle};
use frank_tui::utils::visible_width;

/// One segment as the bar draws it: its text pieces in their colours.
struct Module {
    segment: Segment,
    parts: Vec<(String, Option<Color>)>,
    /// Each usage bar drawn: its window's index in the reading and its filled cells' index in `parts`.
    /// Its empty cells follow.
    bars: Vec<(usize, usize)>,
    /// What the usage bars are drawn from, so `fit` can shrink them.
    usage: Option<UsageBarsState>,
    /// The session a tab module switches to. `None` for every other module.
    session: Option<String>,
}

/// The usage module's bars and how they are cut to fit: the cells per bar, whether every window shows
/// and whether each label keeps its account.
struct UsageBarsState {
    plan: Option<String>,
    bars: Vec<UsageBar>,
    cells: usize,
    long_windows: bool,
    labels: bool,
}

/// What `draw` returns: the rows the bar used and each usage bar's cells, in bar order. `usage_bars`
/// is empty unless the usage segment draws its windows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopbarPlaces {
    pub rows: u16,
    pub usage_bars: Vec<Rect>,
    /// Each tab drawn with its rect and session id, in drawing order.
    pub tabs: Vec<(Rect, String)>,
}

/// How one row of modules is drawn. `caps` is `None` for bars, which draw no rounded ends.
struct RowStyle<'a> {
    caps: Option<(&'a str, &'a str)>,
    bg: u8,
    /// The pulse colour the landing module flashes between `bg` and, while `beat` is set.
    hot: u8,
    beat: bool,
}

/// The rows the bar uses this frame: 0 when it is off or has no segments, 2 for a strip while a lane,
/// a landing or a build runs, else 1.
pub fn rows(look: &Look, data: &FooterData) -> u16 {
    let top = &look.theme.topbar;
    if !look.topbar.enabled || look.topbar.segments.is_empty() {
        return 0;
    }
    match top.style {
        TopbarStyle::Strip if modules(look, data).iter().any(|m| is_chip(m.segment)) => 2,
        _ => 1,
    }
}

/// Draws the bar on `area` and returns the rows it used and its usage bars. Draws nothing and returns
/// no rows when `rows` is 0.
pub fn draw(frame: &mut Frame<'_>, area: Rect, data: &FooterData, look: &Look) -> TopbarPlaces {
    let rows = rows(look, data);
    if rows == 0 {
        return TopbarPlaces::default();
    }
    let top = &look.theme.topbar;
    let beat = (data.activity_frame / 2).is_multiple_of(2);
    let hot = look.theme.selection_bg;
    let caps =
        (top.style != TopbarStyle::Bars).then_some((top.cap_left.as_str(), top.cap_right.as_str()));
    let modules = modules(look, data);
    let mut drawn = Vec::new();
    let mut tabs = Vec::new();
    match top.style {
        TopbarStyle::Pills | TopbarStyle::Bars => {
            let style = RowStyle {
                caps,
                bg: top.pill_bg_colour,
                hot,
                beat,
            };
            drawn = paint_row(frame, area, 0, grouped(modules), &style, look, &mut tabs);
        }
        TopbarStyle::Strip => {
            let (chips, pills): (Vec<Module>, Vec<Module>) =
                modules.into_iter().partition(|m| is_chip(m.segment));
            let style = RowStyle {
                caps,
                bg: top.pill_bg_colour,
                hot,
                beat,
            };
            paint_row(frame, area, 0, grouped(pills), &style, look, &mut tabs);
            let style = RowStyle {
                caps,
                bg: top.strip_bg_colour,
                hot,
                beat,
            };
            paint_row(
                frame,
                area,
                1,
                [chips, Vec::new(), Vec::new()],
                &style,
                look,
                &mut tabs,
            );
        }
    }
    let count = data.usage.as_ref().map_or(0, |usage| usage.bars.len());
    TopbarPlaces {
        rows,
        usage_bars: usage_slots(&drawn, count),
        tabs,
    }
}

/// One cell per usage window: the cells of the window drawn, or of the drawn window before it when it
/// was dropped. Empty when no usage window was drawn.
fn usage_slots(drawn: &[(usize, Rect)], count: usize) -> Vec<Rect> {
    (0..count)
        .filter_map(|origin| {
            drawn
                .iter()
                .rev()
                .find(|(at, _)| *at <= origin)
                .map(|(_, rect)| *rect)
        })
        .collect()
}

/// The lanes, landing and build modules: the strip's second row.
fn is_chip(segment: Segment) -> bool {
    matches!(segment, Segment::Lanes | Segment::Landing | Segment::Build)
}

/// The modules that draw, in segment order. A segment with nothing to show has no module; the tabs
/// segment has one module per tab.
fn modules(look: &Look, data: &FooterData) -> Vec<Module> {
    look.topbar
        .segments
        .iter()
        .flat_map(|&segment| {
            if segment == Segment::Tabs {
                tab_modules(look, data)
            } else {
                segment_module(segment, look, data).into_iter().collect()
            }
        })
        .collect()
}

/// One module per session tab, each its own pill, in drawing order.
fn tab_modules(look: &Look, data: &FooterData) -> Vec<Module> {
    tab_texts(data, look)
        .into_iter()
        .map(|(session, piece)| Module {
            segment: Segment::Tabs,
            parts: vec![piece],
            bars: Vec::new(),
            usage: None,
            session: Some(session.to_owned()),
        })
        .collect()
}

/// The module `segment` draws, or `None` when it has nothing to show.
fn segment_module(segment: Segment, look: &Look, data: &FooterData) -> Option<Module> {
    let top = &look.theme.topbar;
    let mut parts = segment_text(segment, data, look)?;
    let colour = colour_of(segment, data, look);
    let mut usage = None;
    if segment == Segment::Usage
        && top.style == TopbarStyle::Bars
        && top.usage_windows
        && let Some(reading) = data.usage.as_ref().filter(|usage| !usage.bars.is_empty())
    {
        usage = Some(UsageBarsState {
            plan: reading.plan.clone(),
            bars: reading.bars.clone(),
            cells: look.theme.footer.bar_width_cells,
            long_windows: true,
            labels: true,
        });
    } else if top.style == TopbarStyle::Bars
        && let Some(percent) = percent_of(segment, data)
    {
        let over = match (segment, data.ctx.as_ref()) {
            (Segment::Context, Some(counts)) if context_over(counts) => {
                look.footer.context_over_mark.as_str()
            }
            _ => "",
        };
        parts = bar_parts(percent, over, colour, look);
    } else if let Some(index) = colour {
        for part in &mut parts {
            part.1 = Some(Color::Indexed(index));
        }
    }
    let mut module = Module {
        segment,
        parts,
        bars: Vec::new(),
        usage,
        session: None,
    };
    rerender_usage(&mut module, look);
    Some(module)
}

/// Rewrites a usage module's parts and bars from its state. Does nothing for other modules.
fn rerender_usage(module: &mut Module, look: &Look) {
    if let Some(state) = &module.usage {
        (module.parts, module.bars) = usage_bars_parts(state, look);
    }
}

/// The colour a module draws in, from the top bar's theme. `None` leaves the segment's own colour.
fn colour_of(segment: Segment, data: &FooterData, look: &Look) -> Option<u8> {
    let top = &look.theme.topbar;
    Some(match segment {
        Segment::Model => top.model_colour,
        Segment::Session => top.session_colour,
        Segment::Context => {
            let percent = percent_of(segment, data)?;
            if percent >= u64::from(look.theme.footer.context_full_percent) {
                top.context_full_colour
            } else if percent >= u64::from(look.theme.footer.context_warn_percent) {
                top.context_warn_colour
            } else {
                top.context_colour
            }
        }
        Segment::Usage => top.usage_colour,
        Segment::Lanes => top.lanes_colour,
        Segment::Landing => top.landing_colour,
        Segment::Build => top.build_colour,
        Segment::Clock => top.clock_colour,
        Segment::Pool => top.pool_colour,
        _ => return None,
    })
}

/// The percent a bar segment shows: the context's used share of its window capped at 100, or the usage window's reading.
fn percent_of(segment: Segment, data: &FooterData) -> Option<u64> {
    match segment {
        Segment::Context => {
            let counts = data.ctx.as_ref()?;
            (counts.limit > 0).then(|| (counts.used.saturating_mul(100) / counts.limit).min(100))
        }
        Segment::Usage => Some(data.usage.as_ref()?.percent.round() as u64),
        _ => None,
    }
}

/// A bar of `look.theme.footer`'s bar cells filled to `percent`, then the percent and `over` in `colour`.
fn bar_parts(
    percent: u64,
    over: &str,
    colour: Option<u8>,
    look: &Look,
) -> Vec<(String, Option<Color>)> {
    let cells = look.theme.footer.bar_width_cells;
    let filled = ((percent.min(100) as f64 / 100.0) * cells as f64).round() as usize;
    let indexed = |index: u8| Some(Color::Indexed(index));
    vec![
        (
            look.theme.footer.bar_filled.repeat(filled),
            indexed(look.theme.topbar.bar_filled_colour),
        ),
        (
            look.theme.footer.bar_empty.repeat(cells - filled),
            indexed(look.theme.topbar.bar_empty_colour),
        ),
        (format!(" {percent}%{over}"), colour.and_then(indexed)),
    ]
}

/// The parts of a usage segment and, for each drawn bar, its window index and filled part.
type UsageParts = (Vec<(String, Option<Color>)>, Vec<(usize, usize)>);

/// The usage segment's plan, then one bar per window that is drawn, each with its label and rounded
/// percent.
fn usage_bars_parts(state: &UsageBarsState, look: &Look) -> UsageParts {
    let cells = state.cells;
    let indexed = |index: u8| Some(Color::Indexed(index));
    let mut parts = Vec::new();
    let mut bars = Vec::new();
    if let Some(plan) = &state.plan {
        parts.push((format!("{plan} "), indexed(look.theme.topbar.plan_colour)));
    }
    for (i, (bar, starts_run)) in state.bars.iter().zip(run_starts(&state.bars)).enumerate() {
        if !state.long_windows && !starts_run {
            continue;
        }
        let label = match (state.labels, bar.label.rsplit_once(' ')) {
            (true, _) | (false, None) => bar.label.as_str(),
            (false, Some((_, token))) => token,
        };
        let percent = bar.percent.clamp(0.0, 100.0);
        let filled = ((percent / 100.0) * cells as f64).round() as usize;
        let lead = if i == 0 { "" } else { " " };
        parts.push((
            format!("{lead}{label} "),
            indexed(look.theme.topbar.usage_colour),
        ));
        bars.push((i, parts.len()));
        parts.push((
            look.theme.footer.bar_filled.repeat(filled),
            indexed(look.theme.topbar.bar_filled_colour),
        ));
        parts.push((
            look.theme.footer.bar_empty.repeat(cells - filled),
            indexed(look.theme.topbar.bar_empty_colour),
        ));
        parts.push((
            format!(" {}%", percent.round() as u64),
            indexed(look.theme.topbar.usage_colour),
        ));
    }
    (parts, bars)
}

/// For each usage window, whether it starts a run: the account is the text before the label's last
/// space, and a label with no space is a run of its own.
fn run_starts(bars: &[UsageBar]) -> Vec<bool> {
    let mut previous = None;
    bars.iter()
        .map(|bar| {
            let account = bar.label.rsplit_once(' ').map(|(account, _)| account);
            let starts = !matches!((previous, account), (Some(p), Some(a)) if p == a);
            previous = account;
            starts
        })
        .collect()
}

/// The width each module keeps when the row is too narrow: the lowest keep drops first.
fn keep(segment: Segment) -> u8 {
    match segment {
        Segment::Clock => 3,
        Segment::Session => 4,
        Segment::Build => 5,
        Segment::Landing => 6,
        Segment::Usage => 7,
        Segment::Context => 8,
        Segment::Model => 9,
        Segment::Lanes => 10,
        _ => 5,
    }
}

/// Model and session on the left, context and usage in the middle, the rest on the right, each group
/// in segment order.
fn grouped(modules: Vec<Module>) -> [Vec<Module>; 3] {
    let mut groups: [Vec<Module>; 3] = Default::default();
    for module in modules {
        let index = match module.segment {
            Segment::Model | Segment::Session => 0,
            Segment::Context | Segment::Usage => 1,
            _ => 2,
        };
        groups[index].push(module);
    }
    groups
}

fn module_width(module: &Module, caps: bool) -> usize {
    let text: usize = module
        .parts
        .iter()
        .map(|(text, _)| visible_width(text))
        .sum();
    text + if caps { 4 } else { 2 }
}

fn group_width(group: &[Module], caps: bool) -> usize {
    group.iter().map(|m| module_width(m, caps)).sum::<usize>() + group.len().saturating_sub(1)
}

/// Drops the lowest-keep module until the row fits `width`, one cell between modules. The usage
/// module shrinks first when it is the one that would drop.
fn fit(groups: &mut [Vec<Module>; 3], caps: bool, width: usize, look: &Look) {
    loop {
        let total: usize = groups
            .iter()
            .flatten()
            .map(|m| module_width(m, caps) + 1)
            .sum();
        if total + 2 <= width {
            return;
        }
        let lowest = groups
            .iter()
            .enumerate()
            .flat_map(|(g, group)| {
                group
                    .iter()
                    .enumerate()
                    .map(move |(i, m)| (g, i, keep(m.segment)))
            })
            .min_by_key(|&(_, _, keep)| keep);
        let Some((g, i, _)) = lowest else {
            return;
        };
        if groups[g][i].usage.is_some() && tighten_usage(&mut groups[g][i], total + 2 - width, look)
        {
            continue;
        }
        groups[g].remove(i);
    }
}

/// Makes the usage module one step narrower: its bars lose cells, then its later windows of each
/// account go, then its account names. Returns false when no step is left.
fn tighten_usage(module: &mut Module, overflow: usize, look: &Look) -> bool {
    let drawn = module.bars.len();
    let Some(state) = module.usage.as_mut() else {
        return false;
    };
    if state.cells > 1 {
        // Each bar loses `k` cells, so the drawn bars lose at least `overflow` between them.
        let k = overflow.div_ceil(drawn).min(state.cells - 1);
        state.cells -= k;
    } else if state.long_windows
        && run_starts(&state.bars)
            .iter()
            .filter(|&&start| start)
            .count()
            < state.bars.len()
    {
        state.long_windows = false;
    } else if state.labels && state.bars.iter().any(|bar| bar.label.contains(' ')) {
        state.labels = false;
    } else {
        return false;
    }
    rerender_usage(module, look);
    true
}

/// Draws the left, centre and right groups on row `y` of `area`, one cell between modules. Returns
/// each usage bar drawn with its window index, in paint order, and pushes each tab drawn onto `tabs`.
fn paint_row(
    frame: &mut Frame<'_>,
    area: Rect,
    y: u16,
    mut groups: [Vec<Module>; 3],
    style: &RowStyle<'_>,
    look: &Look,
    tabs: &mut Vec<(Rect, String)>,
) -> Vec<(usize, Rect)> {
    let full = usize::from(area.width);
    let caps = style.caps.is_some();
    fit(&mut groups, caps, full, look);
    let (lw, cw, rw) = (
        group_width(&groups[0], caps),
        group_width(&groups[1], caps),
        group_width(&groups[2], caps),
    );
    let lx = 1;
    let rx = full.saturating_sub(rw + 1);
    let mut cx = full.saturating_sub(cw) / 2;
    cx = cx
        .max(lx + lw + 1)
        .min(rx.saturating_sub(cw + 1).max(lx + lw + 1));
    let mut usage_bars = Vec::new();
    for (group, x0) in groups.iter().zip([lx, cx, rx]) {
        let mut x = x0;
        for module in group {
            let w = module_width(module, caps);
            if x + w > full {
                break;
            }
            let bg = if module.segment == Segment::Landing && style.beat {
                style.hot
            } else {
                style.bg
            };
            let line = paint(module, style.caps, bg);
            let rect = Rect::new(area.x + x as u16, area.y + y, w as u16, 1);
            frame.render_widget(Paragraph::new(line), rect);
            if let Some(session) = &module.session {
                tabs.push((rect, session.clone()));
            }
            usage_bars.extend(bar_rects(module, style.caps, area, x, y));
            x += w + 1;
        }
    }
    usage_bars
}

/// The cells of each usage bar of `module` when it is drawn at column `x` of row `y` of `area`, with
/// its window index. Each bar runs from its filled part to the end of its empty part.
fn bar_rects(
    module: &Module,
    caps: Option<(&str, &str)>,
    area: Rect,
    x: usize,
    y: u16,
) -> Vec<(usize, Rect)> {
    // The left cap, then the space `paint` draws before the parts.
    let lead = caps.map_or(0, |(left, _)| visible_width(left)) + 1;
    let mut starts = Vec::with_capacity(module.parts.len());
    let mut at = lead;
    for (text, _) in &module.parts {
        starts.push(at);
        at += visible_width(text);
    }
    module
        .bars
        .iter()
        .map(|&(origin, first)| {
            // The bar ends where its percent part starts.
            let (start, end) = (starts[first], starts[first + 2]);
            let rect = Rect::new(
                area.x + (x + start) as u16,
                area.y + y,
                (end - start) as u16,
                1,
            );
            (origin, rect)
        })
        .collect()
}

/// One module's spans on background `bg`, rounded by `caps` when given.
fn paint(module: &Module, caps: Option<(&str, &str)>, bg: u8) -> Line<'static> {
    let bg = Color::Indexed(bg);
    let mut spans = Vec::new();
    if let Some((left, _)) = caps {
        spans.push(Span::styled(left.to_owned(), Style::default().fg(bg)));
    }
    spans.push(Span::styled(" ", Style::default().bg(bg)));
    for (text, colour) in &module.parts {
        let mut style = Style::default().bg(bg);
        if let Some(colour) = colour {
            style = style.fg(*colour);
        }
        spans.push(Span::styled(text.clone(), style));
    }
    spans.push(Span::styled(" ", Style::default().bg(bg)));
    if let Some((_, right)) = caps {
        spans.push(Span::styled(right.to_owned(), Style::default().fg(bg)));
    }
    Line::from(spans)
}

