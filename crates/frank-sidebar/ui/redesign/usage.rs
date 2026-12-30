//! The Usage body: a fixed head, then a scrolling body from the live plan limits and the published day
//! (`usage_db::day`) and the token ranges the host sends (`config::token_usage`). The head is the view switcher, and
//! under it the range line when token ranges are there. `g` switches between view a (TOKENS, ACCOUNTS, SPEND by
//! model, SPEND by seat) and view b (TRENDS); FAILED REQUESTS follows in both, and `w` shows or hides a REQUESTS
//! table under it. `r` steps the shown range, which every figure and heading names through `last`. A value the sources
//! do not carry draws `-`. The body is indented one column, with a blank row above the first block and after each one.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::KeyCode;
use crate::panel_scroll::PanelScroll;
use crate::panel_data::usage_db::{self, DayUsage, RecentRequest};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use crate::mock_design::{
    Row, Slot, Theme, bar, clip, fit, fmt_secs, paint as paint_row, provider_head, rfit, section, with_docked_theme,
};
use crate::ui::config::{TokenRangeView, TokenRow};
use crate::ui::kit::wrap_parts;
use crate::ui::plan_quota::{self, BalanceLine, PlanLimit, PlanLimitSource};
use crate::ui::tabs::usage::usage_graph;
use crate::ui::tabs::usage::usage_graph_bars::PALETTE;
use crate::ui::tabs::usage::usage_tokens;

thread_local! {
    /// The Usage body's scroll offset, kept as the shared `PanelScroll` the other tabs use.
    static SCROLL: RefCell<PanelScroll> = RefCell::new(PanelScroll::default());
    /// The line count and the height the last paint saw, so a key or wheel turn clamps against them.
    static METRICS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static SHOWN: Cell<Shown> = const { Cell::new(Shown { trends: false, requests: false, reveal: false }) };
}

/// What the keys chose to show.
#[derive(Clone, Copy)]
struct Shown {
    /// View b (TRENDS) instead of view a.
    trends: bool,
    /// The REQUESTS table is on.
    requests: bool,
    /// The next paint scrolls the REQUESTS table into view.
    reveal: bool,
}

/// What the blocks read: the published day, the token ranges when the host sent any, the shown range and the span
/// of that range, which every heading names through `last`.
struct View<'a> {
    day: Option<&'a DayUsage>,
    tokens: Option<&'a [TokenRangeView]>,
    range: Option<&'a TokenRangeView>,
    span_ms: i64,
}

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// The period a heading names, in the one set of words every heading uses: hours up to a day, days above.
fn last(span_ms: i64) -> String {
    if span_ms <= DAY_MS { format!("last {}h", span_ms / HOUR_MS) } else { format!("last {}d", span_ms / DAY_MS) }
}

/// Paints the head on the first rows of `area` and the body under it, indented one column, from the line the
/// scroll offset names down. A cut body ends in the host's `N more` row, as the Rows bodies do.
pub fn paint(frame: &mut Frame<'_>, area: Rect) {
    let day = usage_db::day();
    let limits = match plan_quota::current_source() {
        PlanLimitSource::Fixed(limits) => plan_quota::ordered_plan_limits(limits),
        PlanLimitSource::None => Vec::new(),
    };
    let balances = plan_quota::current_balances();
    let token_view = crate::ui::config::token_usage();
    let tokens = token_view.as_deref().map(|view| view.ranges.as_slice()).filter(|ranges| !ranges.is_empty());
    let range = tokens.map(usage_graph::shown_range);
    let span_ms = range.map_or(DAY_MS, |range| i64::try_from(range.span_ms).unwrap_or(i64::MAX));
    let view = View { day: day.as_deref(), tokens, range, span_ms };
    let shown = SHOWN.get();
    SHOWN.set(Shown { reveal: false, ..shown });
    with_docked_theme(|th| {
        let head: u16 = if tokens.is_some() { 2 } else { 1 };
        let body = Rect {
            x: area.x.saturating_add(1),
            y: area.y.saturating_add(head),
            width: area.width.saturating_sub(1),
            height: area.height.saturating_sub(head),
        };
        let (rows, requests_at) = body_rows(th, &view, &limits, &balances, shown, usize::from(body.width));
        let height = usize::from(body.height);
        let offset = SCROLL.with(|state| {
            let mut state = state.borrow_mut();
            state.clamp(rows.len(), height);
            if let Some(head) = requests_at.filter(|_| shown.reveal) {
                let last = (head + 6).min(rows.len().saturating_sub(1));
                // A cut body gives its last line to the `N more` row drawn below.
                let visible = height - usize::from(height > 1 && rows.len() > state.offset + height);
                if head < state.offset || last >= state.offset + visible {
                    state.offset = head;
                    state.clamp(rows.len(), height);
                }
            }
            state.offset
        });
        METRICS.set((rows.len(), height));
        let mut drawn = height;
        let left = rows.len().saturating_sub(offset);
        if height > 1
            && left > height
            && let Some(active) = crate::ui::strip::index_of("usage")
        {
            // The `N more` row is the shared Rows painter's: over blank lines it draws that row alone, or nothing when
            // the host names none. The one-line call first drops an offset the classic Usage tab may have left there.
            crate::ui::tabs::paint_rows(frame, body, active, &[Line::default()]);
            crate::ui::tabs::paint_rows(frame, body, active, &vec![Line::default(); left]);
            let (buf, bottom) = (frame.buffer_mut(), body.bottom() - 1);
            if (body.left()..body.right()).any(|x| buf[(x, bottom)].symbol() != " ") {
                drawn -= 1;
            }
        }
        let buf = frame.buffer_mut();
        if area.height > 0 {
            paint_row(buf, th, area, area.y, &switcher(th, shown, usize::from(area.width)));
        }
        if area.height > 1
            && let (Some(ranges), Some(range)) = (tokens, range)
        {
            paint_row(buf, th, area, area.y + 1, &range_line(th, ranges, range, usize::from(area.width)));
        }
        for (line, row) in rows.iter().skip(offset).take(drawn).enumerate() {
            paint_row(buf, th, body, body.y + line as u16, row);
        }
    });
}

/// A key over the docked Usage body: `g` switches the view from the top, `w` shows or hides REQUESTS, and the rest
/// are the scroll keys the shared tab scroll takes, clamped to the lines the last paint saw. Says whether the key
/// was taken.
pub fn key(code: KeyCode) -> bool {
    let shown = SHOWN.get();
    match code {
        KeyCode::Char('g') => {
            SHOWN.set(Shown { trends: !shown.trends, ..shown });
            SCROLL.with(|state| state.borrow_mut().offset = 0);
            true
        }
        KeyCode::Char('w') => {
            SHOWN.set(Shown { requests: !shown.requests, reveal: !shown.requests, ..shown });
            true
        }
        _ => {
            let (total, viewport) = METRICS.get();
            SCROLL.with(|state| state.borrow_mut().apply_key(code, total, viewport))
        }
    }
}

/// One mouse wheel turn over the docked Usage body, scrolling `rows` lines.
pub fn wheel(up: bool, rows: usize) {
    let (total, viewport) = METRICS.get();
    let delta = isize::try_from(rows).unwrap_or(isize::MAX);
    SCROLL.with(|state| state.borrow_mut().scroll_by(if up { -delta } else { delta }, total, viewport));
}

/// The head line: the two views with the shown one in the focus style, and the two keys. A row too narrow for the
/// long form takes the short one.
fn switcher(th: &Theme, shown: Shown, w: usize) -> Row {
    // The cells of the long form; both of its verbs are as long.
    let long = w >= 63;
    let (key, faint) = (th.bold(Slot::Key), th.fg(Slot::Faint));
    let focus = focus(th);
    let style = |on: bool| if on { focus } else { th.fg(Slot::Label) };
    let (lead, windows, gap, verb) = match (long, shown.requests) {
        (true, true) => (" graph ", " a windows + spend ", "  ", " hides requests"),
        (true, false) => (" graph ", " a windows + spend ", "  ", " shows requests"),
        (false, _) => ("", " a spend ", " ", " requests"),
    };
    Row::new()
        .s(lead, faint)
        .s(windows, style(!shown.trends))
        .s(" b trends ", style(shown.trends))
        .s(gap, faint)
        .s("g", key)
        .s(" next · ", faint)
        .s("w", key)
        .s(verb, faint)
}

/// The shown focus style: the switcher's and the range line's shown name.
fn focus(th: &Theme) -> Style {
    th.bold(Slot::Focus).add_modifier(Modifier::REVERSED)
}

/// The range line under the switcher: ` range ` (from 63 cells, as the switcher's lead), each range's label padded
/// one cell each side with the shown one in the focus style, then the two keys. A row narrower than 40 cells takes
/// the short form, which drops the words after the keys.
fn range_line(th: &Theme, ranges: &[TokenRangeView], shown: &TokenRangeView, w: usize) -> Row {
    let long = w >= 40;
    let (key, faint) = (th.bold(Slot::Key), th.fg(Slot::Faint));
    let mut row = Row::new();
    if w >= 63 {
        row = row.s(" range ", faint);
    }
    for range in ranges {
        let style = if range.label == shown.label { focus(th) } else { th.fg(Slot::Label) };
        row = row.s(format!(" {} ", range.label), style);
    }
    row = row.s("  ", faint).s("r", key);
    if long {
        row = row.s(" range · ", faint);
    } else {
        row = row.s(" · ", faint);
    }
    row = row.s("n", key);
    if long {
        row = row.s(" graph", faint);
    }
    row
}

/// The legend under the SPEND blocks, drawn from a 100-column terminal: paid is money, list is account use at list price.
const SPEND_LEGEND: &str = "PAID money paid per use · LIST what account use would cost at list price, not added to paid";

/// Builds the body rows for width `w`: a blank row above the first block and after each one. The second value is
/// the line of the REQUESTS header when that block is on.
fn body_rows(
    th: &Theme,
    view: &View<'_>,
    limits: &[PlanLimit],
    balances: &[BalanceLine],
    shown: Shown,
    w: usize,
) -> (Vec<Row>, Option<usize>) {
    let mut body = vec![Row::new()];
    if shown.trends {
        body.extend(trend_rows(th, view, w));
    } else {
        body.extend(tokens_block(th, view, w));
        body.push(Row::new());
        body.extend(accounts_block(th, limits, balances, w));
        body.push(Row::new());
        body.extend(model_rows(th, view, w));
        body.push(Row::new());
        body.extend(seat_rows(th, view, w));
        if w >= 99 {
            body.push(Row::new().s(fit(SPEND_LEGEND, w), th.fg(Slot::Faint)));
        }
    }
    body.push(Row::new());
    body.extend(failed_rows(th, view, w));
    body.push(Row::new());
    let requests_at = shown.requests.then_some(body.len());
    if shown.requests {
        body.extend(request_rows(th, view.day, w));
        body.push(Row::new());
    }
    (body, requests_at)
}

/// The label column of the TOKENS rows, and the cells of the cache rate text (`100.0%` at most).
const LABEL_W: usize = 11;
const RATE_W: usize = 6;
/// The cells of a TOKENS part's share: `100.0%` at most.
const SHARE_W: usize = 6;
const CACHE_WORDS: &str = "of prompt tokens read from cache";

/// The TOKENS block of view a: the shown range's totals with each part's share of the total, its cache rate, then its
/// caption and graph as the classic Usage tab draws them. Without token ranges it is one row that says how to turn
/// them on. The short token form drops out when the row is too narrow for it; the cache words drop out the same way.
fn tokens_block(th: &Theme, view: &View<'_>, w: usize) -> Vec<Row> {
    const TITLE: &str = "TOKENS";
    let (Some(ranges), Some(range)) = (view.tokens, view.range) else {
        let words: Vec<&str> = "no token reading from the daemon (needs panel.usageTokens = true)".split_whitespace().collect();
        let mut out = vec![section(th, TITLE, "-")];
        out.extend(wrap_parts(&words, " ", w, w).into_iter().map(|text| Row::new().s(text, th.fg(Slot::Faint))));
        return out;
    };
    let t = &range.totals;
    let total = t.input + t.output + t.cache_read + t.cache_write;
    let parts = [
        ("total", total, None),
        ("input", t.input, Some(PALETTE[0])),
        ("output", t.output, Some(PALETTE[1])),
        ("cache read", t.cache_read, Some(PALETTE[2])),
        ("cache write", t.cache_write, Some(PALETTE[3])),
    ];
    let exact: Vec<String> = parts.iter().map(|part| grouped(part.1)).collect();
    let short: Vec<String> = parts.iter().map(|part| format_tokens_u64(part.1)).collect();
    let exact_w = exact.iter().map(|text| text.chars().count()).max().unwrap_or(0).max(RATE_W);
    let short_w = short.iter().map(|text| text.chars().count()).max().unwrap_or(0);
    let with_short = w >= 2 + LABEL_W + 1 + exact_w + 2 + short_w + 2 + SHARE_W;
    let mut out = vec![section(th, TITLE, &format!("{} · {} calls", last(view.span_ms), grouped(t.calls)))];
    for (index, (label, value, colour)) in parts.iter().enumerate() {
        let (mark, label_style) = match colour {
            Some(colour) => (Row::new().s("■ ", Style::default().fg(*colour)), th.fg(Slot::Label)),
            None => (Row::new().sp(2), th.bold(Slot::Value)),
        };
        let mut row = mark.s(fit(label, LABEL_W), label_style).sp(1).s(rfit(&exact[index], exact_w), th.fg(Slot::Value));
        if with_short {
            row = row.sp(2).s(rfit(&short[index], short_w), th.fg(Slot::Label));
        }
        out.push(row.sp(2).s(rfit(&share(*value, total), SHARE_W), th.fg(Slot::Label)));
    }
    let prompt = t.input + t.cache_read + t.cache_write;
    let rate = if prompt == 0 { "-".to_owned() } else { format!("{:.1}%", usage_tokens::hit_rate(t)) };
    let mut row = Row::new()
        .sp(2)
        .s(fit("cache rate", LABEL_W), th.fg(Slot::Label))
        .sp(1)
        .s(rfit(&rate, exact_w), th.fg(Slot::Value));
    if w >= 2 + LABEL_W + 1 + exact_w + 2 + CACHE_WORDS.chars().count() {
        row = row.sp(2).s(CACHE_WORDS, th.fg(Slot::Faint));
    }
    out.push(row);
    out.push(Row::new().s(fit(&usage_graph::caption(ranges), w), th.fg(Slot::Faint)));
    let picture = usage_graph::picture(ranges, u16::try_from(w).unwrap_or(u16::MAX), classic_theme(th));
    out.extend(buffer_rows(&picture));
    out
}

/// The classic Usage tab's colours, taken from this panel's slots, so its graphs draw in the panel's theme.
fn classic_theme(th: &Theme) -> crate::ui::tabs::usage::Theme {
    let colour = |slot: Slot| th.fg(slot).fg.unwrap_or(Color::Reset);
    crate::ui::tabs::usage::Theme {
        text: colour(Slot::Body),
        dim: colour(Slot::Faint),
        header: colour(Slot::Title),
        line: colour(Slot::Border),
        ok: colour(Slot::StDone),
        bad: colour(Slot::StFail),
    }
}

/// The rows of a drawn buffer: each row's cells joined while their style holds. The cells a wide glyph covers are left
/// out, since the glyph draws over them.
fn buffer_rows(buf: &Buffer) -> Vec<Row> {
    let area = buf.area;
    let mut rows = Vec::new();
    for y in area.top()..area.bottom() {
        let mut row = Row::new();
        let mut run = String::new();
        let mut run_style = Style::default();
        let mut covered = 0;
        for x in area.left()..area.right() {
            if covered > 0 {
                covered -= 1;
                continue;
            }
            let cell = &buf[(x, y)];
            let symbol = cell.symbol();
            covered = symbol.width().saturating_sub(1);
            let style = cell.style();
            if style != run_style && !run.is_empty() {
                row = row.s(std::mem::take(&mut run), run_style);
            }
            run_style = style;
            run.push_str(symbol);
        }
        if !run.is_empty() {
            row = row.s(run, run_style);
        }
        rows.push(row);
    }
    rows
}

/// A count with a comma between each group of three digits.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A part's share of the whole to one decimal place, rounded half up, `-` when the whole is zero.
fn share(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "-".to_owned();
    }
    let tenths = (u128::from(part) * 1000 + u128::from(whole) / 2) / u128::from(whole);
    format!("{}.{}%", tenths / 10, tenths % 10)
}

/// The ACCOUNTS block. With no plan limit and no balance reading published it is one `-` row.
fn accounts_block(th: &Theme, limits: &[PlanLimit], balances: &[BalanceLine], w: usize) -> Vec<Row> {
    const TITLE: &str = "ACCOUNTS";
    const FULL: &str = "window use · ↻ time to reset";
    let summary = if TITLE.len() + 2 + FULL.chars().count() <= w { FULL } else { "↻ time to reset" };
    let mut body = vec![section(th, TITLE, summary)];
    let rows = account_rows(th, limits, balances, w, now_ms());
    if rows.is_empty() {
        body.push(Row::new().s(fit("-", w), th.fg(Slot::Faint)));
    }
    body.extend(rows);
    body
}

/// One row of a SPEND block: what a model or a seat used. `paid` is the money paid per use and `list` the
/// account calls at list price, both in dollars; `None` when the source does not carry them. `account` is the
/// account use text, `None` when the row has no account call.
struct Spend {
    key: String,
    calls: u64,
    input: Option<u64>,
    output: Option<u64>,
    failed: u64,
    paid: Option<f64>,
    list: Option<f64>,
    account: Option<String>,
}

/// The rows of one grouping in a range: its capped rows, with the fold `other` left out when the rest is not empty,
/// then the rest rows (`rest_models` or `rest_seats`).
fn kept<'a>(capped: &'a [TokenRow], rest: &'a [TokenRow]) -> impl Iterator<Item = &'a TokenRow> {
    let capped = if rest.is_empty() { capped } else { &capped[..capped.len().saturating_sub(1)] };
    capped.iter().chain(rest)
}

/// SPEND by model. With a range it draws the range's models, a model's name being the part after its first `/`, and
/// rows with one name added up. Without a range it draws the day's models, with no day one `-` row.
fn model_rows(th: &Theme, view: &View<'_>, w: usize) -> Vec<Row> {
    const BY: &str = "by model";
    if let Some(range) = view.range {
        let mut rows: Vec<Spend> = Vec::new();
        for row in kept(&range.by_model, &range.rest_models) {
            let name = row.key.split_once('/').map_or(row.key.as_str(), |(_, model)| model);
            let spend = range_spend(row, name);
            match rows.iter_mut().find(|seen| seen.key == spend.key) {
                Some(seen) => {
                    seen.calls += spend.calls;
                    seen.input = seen.input.zip(spend.input).map(|(a, b)| a + b);
                    seen.output = seen.output.zip(spend.output).map(|(a, b)| a + b);
                    seen.failed += spend.failed;
                    seen.paid = seen.paid.zip(spend.paid).map(|(a, b)| a + b);
                    seen.list = seen.list.zip(spend.list).map(|(a, b)| a + b);
                    seen.account = match (seen.account.take(), spend.account) {
                        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                        (a, b) => a.or(b),
                    };
                }
                None => rows.push(spend),
            }
        }
        return spend_or_none(th, BY, rows, view.span_ms, w);
    }
    let Some(day) = view.day else {
        return vec![spend_head(th, BY, None, view.span_ms, w), Row::new().s(fit("-", w), th.fg(Slot::Faint))];
    };
    let rows = day
        .models
        .iter()
        .map(|m| Spend {
            key: m.model.clone(),
            calls: m.calls,
            input: m.input,
            output: m.output,
            failed: m.failed,
            paid: Some(m.paid_cost_nano_usd),
            list: Some(m.list_cost_nano_usd),
            account: account_text(&m.account_use, m.account_tokens),
        })
        .collect();
    spend_block(th, BY, rows, view.span_ms, w)
}

/// SPEND by seat. With a range it draws the range's seats, with no call `no calls`. Without a range the day's seats:
/// seats not read yet and no calls each draw one row of their own.
fn seat_rows(th: &Theme, view: &View<'_>, w: usize) -> Vec<Row> {
    const BY: &str = "by seat";
    if let Some(range) = view.range {
        let rows = kept(&range.by_seat, &range.rest_seats).map(|row| range_spend(row, &row.key)).collect();
        return spend_or_none(th, BY, rows, view.span_ms, w);
    }
    let note = match view.day.map(|day| day.seats.as_deref()) {
        None => "-",
        Some(None) => "not read yet",
        Some(Some([])) => "no calls",
        Some(Some(seats)) => {
            let rows = seats
                .iter()
                .map(|s| Spend {
                    key: s.seat.clone(),
                    calls: s.calls,
                    input: s.input,
                    output: s.output,
                    failed: s.failed,
                    paid: Some(s.paid_cost_nano_usd),
                    list: Some(s.list_cost_nano_usd),
                    account: account_text(&s.account_use, s.account_tokens),
                })
                .collect();
            return spend_block(th, BY, rows, view.span_ms, w);
        }
    };
    vec![spend_head(th, BY, None, view.span_ms, w), Row::new().s(fit(note, w), th.fg(Slot::Faint))]
}

/// One range row as a SPEND row under `key`. A failed count the range does not carry draws as none.
fn range_spend(row: &TokenRow, key: &str) -> Spend {
    Spend {
        key: key.to_owned(),
        calls: row.calls,
        input: Some(row.input),
        output: Some(row.output),
        failed: row.failed.unwrap_or(0),
        paid: row.paid_cost_nano_usd.map(|nano| nano as f64 / 1e9),
        list: row.list_cost_nano_usd.map(|nano| nano as f64 / 1e9),
        account: account_text(row.account_use.as_deref().unwrap_or(""), row.account_tokens.unwrap_or(0)),
    }
}

/// The account cell of a SPEND row: the account use text, else the account tokens, `None` when there is neither.
fn account_text(text: &str, tokens: u64) -> Option<String> {
    if text.is_empty() {
        (tokens > 0).then(|| format!("{} tok", format_tokens_u64(tokens)))
    } else {
        Some(text.to_owned())
    }
}

/// A dollar amount for a SPEND cell, `-` when the source does not carry it.
fn money(dollars: Option<f64>) -> String {
    dollars.map_or_else(|| "-".to_owned(), |dollars| format!("${dollars:.2}"))
}

/// The SPEND block of a range's rows, or the head with `no calls` when the range has none.
fn spend_or_none(th: &Theme, by: &str, rows: Vec<Spend>, span_ms: i64, w: usize) -> Vec<Row> {
    if rows.is_empty() {
        return vec![spend_head(th, by, None, span_ms, w), Row::new().s(fit("no calls", w), th.fg(Slot::Faint))];
    }
    spend_block(th, by, rows, span_ms, w)
}

/// The SPEND header over the `span_ms` period. A narrow panel drops the period, then the grouping name, and keeps the
/// input total.
fn spend_head(th: &Theme, by: &str, total: Option<u64>, span_ms: i64, w: usize) -> Row {
    const TITLE: &str = "SPEND";
    let input = format!("{} input", k(total));
    let fits = |summary: &String| TITLE.len() + 2 + summary.chars().count() <= w;
    let summary = Some(format!("{by} · {} · {input}", last(span_ms)))
        .filter(fits)
        .or_else(|| Some(format!("{by} · {input}")).filter(fits))
        .unwrap_or(input);
    section(th, TITLE, &summary)
}

/// A SPEND block over the `span_ms` period, most input first. The bar is a row's input against the largest row's input
/// and the percent is its share of the total. The number columns are as wide as their longest text and are never
/// cut. PAID is the money paid per use; from a 100-column terminal INPUT, OUTPUT and LIST (account calls at list price, not
/// added to PAID) show too. ACCOUNT is the account use text, cut to `ACCOUNT_MAX`. A narrow panel shortens the bar's
/// head, then drops the bar; the key takes the cut.
fn spend_block(th: &Theme, by: &str, mut rows: Vec<Spend>, span_ms: i64, w: usize) -> Vec<Row> {
    const ACCOUNT_HEAD: &str = "ACCOUNT";
    const ACCOUNT_MAX: usize = 22;
    const BAR_HEADS: [&str; 2] = ["INPUT, AGAINST THE LARGEST · SHARE", "VS LARGEST · SHARE"];
    const KEY_MIN: usize = 16;
    let faint = th.fg(Slot::Faint);
    let wide = w >= 99;
    rows.sort_by_key(|spend| Reverse(spend.input.unwrap_or(0)));
    let total = rows.iter().filter_map(|spend| spend.input).reduce(|a, b| a + b);
    let largest = rows.iter().filter_map(|spend| spend.input).max().unwrap_or(0);
    let mut heads = vec!["CALLS"];
    if wide {
        heads.extend(["INPUT", "OUTPUT"]);
    }
    heads.extend(["FAIL", "PAID"]);
    if wide {
        heads.push("LIST");
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|spend| {
            let mut cell = vec![spend.calls.to_string()];
            if wide {
                cell.extend([k(spend.input), k(spend.output)]);
            }
            cell.push(if spend.failed > 0 { format!("✗{}", spend.failed) } else { String::new() });
            cell.push(money(spend.paid));
            if wide {
                cell.push(money(spend.list));
            }
            cell
        })
        .collect();
    let widths: Vec<usize> = heads
        .iter()
        .enumerate()
        .map(|(i, head)| cells.iter().map(|row| row[i].chars().count()).fold(head.chars().count(), usize::max) + 1)
        .collect();
    let styles: Vec<Style> = heads
        .iter()
        .map(|head| if *head == "FAIL" { th.bold(Slot::StFail) } else { th.fg(Slot::Body) })
        .collect();
    let nums: usize = widths.iter().sum();
    let accounts: Vec<String> = rows.iter().map(|spend| spend.account.clone().unwrap_or_else(|| "-".to_owned())).collect();
    let account_w = accounts
        .iter()
        .map(|text| text.chars().count())
        .chain(std::iter::once(ACCOUNT_HEAD.len()))
        .max()
        .unwrap_or(0)
        .min(ACCOUNT_MAX);
    let longest = rows.iter().map(|spend| spend.key.chars().count()).max().unwrap_or(0);
    // What the key and the bar's head share: the row less the number columns, the account column and the two gaps.
    let room = w.saturating_sub(nums + account_w + 4);
    let bar_head = BAR_HEADS.into_iter().find(|head| head.chars().count() + KEY_MIN <= room);
    let key_max = room.saturating_sub(bar_head.map_or(5, |head| head.chars().count()));
    let key_w = (longest + 1).max(KEY_MIN).min(key_max);
    let bar_w = bar_head.map_or(0, |_| room.saturating_sub(key_w + 5));

    let mut head = Row::new().s(fit("KEY", key_w), faint);
    for (title, width) in heads.iter().zip(&widths) {
        head = head.s(rfit(title, *width), faint);
    }
    let head = head
        .sp(2)
        .s(fit(ACCOUNT_HEAD, account_w), faint)
        .sp(2)
        .s(bar_head.map_or_else(|| rfit("SHARE", 5), str::to_owned), faint);
    let mut out = vec![spend_head(th, by, total, span_ms, w), head];

    for ((spend, texts), account) in rows.iter().zip(&cells).zip(&accounts) {
        let mut row = Row::new().s(fit(&spend.key, key_w), th.fg(Slot::Value));
        for ((text, width), style) in texts.iter().zip(&widths).zip(&styles) {
            row = row.s(rfit(text, *width), *style);
        }
        row = row.sp(2).s(fit(account, account_w), th.fg(Slot::Label)).sp(2);
        if bar_w > 0 {
            let filled = match spend.input {
                Some(input) if largest > 0 => input.saturating_mul(bar_w as u64) / largest,
                _ => 0,
            };
            row = row.s(fit(&"▇".repeat(filled as usize), bar_w), th.fg(Slot::MeterCool));
        }
        let share = match (spend.input, total) {
            (Some(input), Some(total)) if total > 0 => u32::try_from(input * 100 / total).ok(),
            _ => None,
        };
        out.push(row.s(share.map_or_else(|| format!(" {:>3} ", "-"), |share| format!(" {share:>3}%")), th.fg(Slot::Label)));
    }
    out
}

/// The FAILED REQUESTS block: the first 8 failures of the shown span, the reason in words. Columns are as wide as their
/// longest text; a narrow row takes cells from the account, then the model, and wraps the reason onto rows under its
/// column, or under the time when that column is narrower than 10 cells.
fn failed_rows(th: &Theme, view: &View<'_>, w: usize) -> Vec<Row> {
    let failed = match view.range {
        Some(range) => range.totals.failed.map_or_else(|| "-".to_owned(), |failed| failed.to_string()),
        None => view.day.map_or_else(|| "-".to_owned(), |day| day.failed.to_string()),
    };
    let mut out = vec![section(th, "FAILED REQUESTS", &format!("{failed} in the {}", last(view.span_ms)))];
    let now = now_ms();
    let since = now.saturating_sub(view.span_ms);
    let shown: Vec<_> = view
        .day
        .iter()
        .flat_map(|day| &day.failures)
        .filter(|call| call.at_ms >= since)
        .take(8)
        .map(|call| {
            let time = local_time(call.at_ms, stamp_format(call.at_ms, now, CLOCK));
            let account = call.account.as_deref().map_or_else(|| "-".to_owned(), plan_quota::drawn_account);
            (time, call.model.as_str(), account, reason_words(&call.reason))
        })
        .collect();
    let mut model_w = shown.iter().map(|call| call.1.chars().count() + 1).max().unwrap_or(0).min(30);
    let mut account_w = shown.iter().map(|call| call.2.chars().count() + 1).max().unwrap_or(0).min(14);
    let reason_w = shown.iter().map(|call| call.3.chars().count()).max().unwrap_or(0);
    let mut over = (3 + 9 + model_w + account_w + reason_w).saturating_sub(w);
    for width in [&mut account_w, &mut model_w] {
        let cut = over.min(width.saturating_sub(8));
        *width -= cut;
        over -= cut;
    }
    let column = 3 + 9 + model_w + account_w;
    let inline = w.saturating_sub(column) >= 10;
    let indent = if inline { column } else { 3 };
    for (time, model, account, reason) in shown {
        let words: Vec<&str> = reason.split_whitespace().collect();
        let mut parts = wrap_parts(&words, " ", w.saturating_sub(indent), w.saturating_sub(indent)).into_iter();
        let first = if inline { parts.next() } else { None };
        out.push(
            Row::new()
                .s(" ✗ ", th.bold(Slot::StFail))
                .s(fit(&time, 9), th.fg(Slot::Label))
                .s(fit(&clip(model, model_w.saturating_sub(1)), model_w), th.fg(Slot::Value))
                .s(fit(&clip(&account, account_w.saturating_sub(1)), account_w), th.fg(Slot::Label))
                .s(first.unwrap_or_default(), th.fg(Slot::StFail)),
        );
        out.extend(parts.map(|text| Row::new().sp(indent).s(text, th.fg(Slot::StFail))));
    }
    out
}

const CLOCK: &str = "%H:%M:%S";

/// The format of a stamp: `day_clock` within a day of `now_ms`, its date (`%b %d`) past that.
fn stamp_format(at_ms: i64, now_ms: i64, day_clock: &'static str) -> &'static str {
    if now_ms.saturating_sub(at_ms) > DAY_MS { "%b %d" } else { day_clock }
}

/// `at_ms` in local time as `format` writes it, `-` for a stamp chrono cannot represent.
fn local_time(at_ms: i64, format: &str) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .map_or_else(|| "-".to_owned(), |at| at.with_timezone(&chrono::Local).format(format).to_string())
}

/// The TRENDS block: the token and latency graphs over the newest buckets of the view's span, oldest left. Each
/// bucket is one column, or `w / buckets` cells when the body is at least twice as wide as the buckets.
fn trend_rows(th: &Theme, view: &View<'_>, w: usize) -> Vec<Row> {
    let secs = |ms: i64| fmt_secs(u32::try_from(ms / 1000).unwrap_or(u32::MAX));
    let entry = view.day.map(|day| day.trends.iter().find(|trends| trends.span_ms == view.span_ms));
    let (bucket_ms, all) = match entry {
        None => (0, &[][..]),
        Some(Some(trends)) => (trends.bucket_ms, trends.buckets.as_slice()),
        Some(None) => {
            return vec![section(th, "TRENDS", "newest right"), Row::new().s(fit("not read yet", w), th.fg(Slot::Faint))];
        }
    };
    let buckets = &all[all.len().saturating_sub(w)..];
    let summary = if buckets.is_empty() {
        "newest right".to_owned()
    } else if buckets.len() == all.len() {
        format!("one column per {} · {} · newest right", secs(bucket_ms), last(view.span_ms))
    } else {
        let span = bucket_ms.saturating_mul(i64::try_from(buckets.len()).unwrap_or(i64::MAX));
        format!("one column per {} · last {} · newest right", secs(bucket_ms), secs(span))
    };
    let cell = if buckets.is_empty() || w < 2 * buckets.len() { 1 } else { w / buckets.len() };
    let tokens: Vec<Option<u64>> = buckets.iter().map(|bucket| Some(bucket.tokens)).collect();
    let latency: Vec<Option<u64>> = buckets.iter().map(|bucket| bucket.latency_ms).collect();
    let mut out = vec![section(th, "TRENDS", &summary)];
    out.extend(graph_rows(th, "tokens", &tokens, format_tokens_u64, Slot::MeterCool, cell));
    out.push(Row::new());
    out.extend(graph_rows(th, "latency", &latency, ms_text, Slot::StTool, cell));
    out
}

/// The cells of a graph's bar rows.
const GRAPH_ROWS: u64 = 6;

/// One graph: its label row, then `GRAPH_ROWS` rows of block glyphs scaled to the peak, each column `cell` cells wide.
/// A `None` value is a gap: an empty column left out of the peak. With no values there are no bar rows.
fn graph_rows(th: &Theme, name: &str, values: &[Option<u64>], text: fn(u64) -> String, slot: Slot, cell: usize) -> Vec<Row> {
    const EIGHTHS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let shown = |value: Option<u64>| value.map_or_else(|| "-".to_owned(), text);
    let now = values.last().copied().flatten();
    let peak = values.iter().flatten().copied().max();
    let mut out = vec![
        Row::new()
            .s(fit(name, 9), th.bold(Slot::Value))
            .s(format!("now {} · peak {}", shown(now), shown(peak)), th.fg(Slot::Label)),
    ];
    if values.is_empty() {
        return out;
    }
    // Each column's height in eighths of a row; a nonzero value is at least one.
    let heights: Vec<u64> = values
        .iter()
        .map(|value| match (value, peak) {
            (Some(value), Some(peak)) if *value > 0 => {
                ((u128::from(*value) * u128::from(GRAPH_ROWS * 8) / u128::from(peak)) as u64).max(1)
            }
            _ => 0,
        })
        .collect();
    for below in (0..GRAPH_ROWS).rev() {
        let line: String = heights
            .iter()
            .flat_map(|height| std::iter::repeat_n(EIGHTHS[height.saturating_sub(below * 8).min(8) as usize], cell))
            .collect();
        out.push(Row::new().s(line, th.fg(slot)));
    }
    out
}

/// A duration as the request table and the latency graph write it: seconds under a minute, else minutes or hours.
fn ms_text(ms: u64) -> String {
    if ms < 60_000 { format!("{:.1}s", ms as f64 / 1000.0) } else { fmt_secs(u32::try_from(ms / 1000).unwrap_or(u32::MAX)) }
}

/// The REQUESTS columns: header, cells, and the least width that keeps the column. MODEL is the second, and the
/// columns from TTFT on are right-aligned. COST is the call's list-price cost from the metrics index, paid or
/// account. A row too narrow for the columns every width keeps shortens TIME and STATUS (`request_rows`).
const COLS: [(&str, usize, usize); 11] = [
    ("TIME", 8, 0),
    ("MODEL", 20, 0),
    ("ACCOUNT", 12, 90),
    ("STATUS", 9, 0),
    ("TTFT", 6, 70),
    ("LATENCY", 8, 0),
    ("SPEED", 7, 60),
    ("IN", 6, 80),
    ("OUT", 6, 80),
    ("CACHED", 7, 100),
    ("COST", 7, 0),
];

/// The REQUESTS block: every recent request in the feed's order. A narrow row drops columns, then MODEL gives up
/// cells, down to 8. A row still too narrow then writes TIME in 6 cells and STATUS as its mark alone.
fn request_rows(th: &Theme, day: Option<&DayUsage>, w: usize) -> Vec<Row> {
    let faint = th.fg(Slot::Faint);
    let mut out = vec![section(th, "REQUESTS", "newest first · w hides")];
    let recent = match day {
        Some(day) if !day.recent.is_empty() => &day.recent,
        _ => {
            let note = if day.is_some() { "no requests" } else { "-" };
            out.push(Row::new().s(fit(note, w), faint));
            return out;
        }
    };
    let keep = COLS.map(|col| w >= col.2);
    let gap = if w >= 130 { 2 } else { 1 };
    let mut widths = COLS.map(|col| col.1);
    // The cells the kept columns take, one gap each.
    let used = |widths: &[usize; 11]| -> usize {
        widths.iter().zip(keep).filter(|(_, keep)| *keep).map(|(width, _)| width + gap).sum()
    };
    const MODEL_MIN: usize = 8;
    let narrow = used(&widths) - (widths[1] - MODEL_MIN) > gap + w;
    if narrow {
        widths[0] = 6;
        widths[3] = 1;
    }
    widths[1] -= used(&widths).saturating_sub(gap + w).min(widths[1] - MODEL_MIN);
    let line = |cells: [(String, Style); 11]| {
        let mut row = Row::new();
        let mut first = true;
        for (i, (text, style)) in cells.into_iter().enumerate().filter(|(i, _)| keep[*i]) {
            if !std::mem::take(&mut first) {
                row = row.sp(gap);
            }
            row = row.s(if i >= 4 { rfit(&text, widths[i]) } else { fit(&text, widths[i]) }, style);
        }
        row
    };
    let mut head = COLS.map(|col| (col.0.to_owned(), faint));
    if narrow {
        head[3].0.clear();
    }
    out.push(line(head));
    let now = now_ms();
    out.extend(recent.iter().map(|request| line(request_cells(th, request, now, narrow))));
    out
}

/// One request's cells in `COLS` order. A request older than 24 hours shows its date for its time. A `narrow` row
/// drops the seconds from the time and writes the status as its mark.
fn request_cells(th: &Theme, request: &RecentRequest, now_ms: i64, narrow: bool) -> [(String, Style); 11] {
    let dash = || "-".to_owned();
    let time = stamp_format(request.at_ms, now_ms, if narrow { "%H:%M" } else { CLOCK });
    let (account, account_style) = match &request.account {
        Some(account) => (plan_quota::drawn_account(account), th.fg(Slot::Label)),
        None => (dash(), th.fg(Slot::Faint)),
    };
    let ok = request.outcome == "ok";
    let status = match request.http_status {
        _ if narrow => if ok { "✓" } else { "✗" }.to_owned(),
        Some(code) if ok => format!("✓ {code}"),
        None if ok => "✓ ok".to_owned(),
        Some(code) if code >= 400 => format!("✗ {code}"),
        _ => format!("✗ {}", request.outcome),
    };
    let body = th.fg(Slot::Body);
    [
        (local_time(request.at_ms, time), th.fg(Slot::Faint)),
        (request.model.clone(), th.fg(Slot::Value)),
        (account, account_style),
        (status, th.fg(if ok { Slot::StDone } else { Slot::StFail })),
        (request.ttft_ms.map_or_else(dash, ms_text), body),
        (request.latency_ms.map_or_else(dash, ms_text), body),
        (request.tok_per_sec.map_or_else(dash, |speed| format!("{}/s", speed.round() as u64)), th.fg(Slot::StStream)),
        (k(request.input), body),
        (k(request.output), body),
        (k(request.cache_read), th.fg(Slot::Label)),
        (request.cost_nano_usd.map_or_else(dash, |nano| format!("${:.3}", nano as f64 / 1e9)), th.fg(Slot::Value)),
    ]
}

/// A recorded failure reason (`<class> <status>`, `<class>`, `<status>` or an outcome) in words, the HTTP status
/// first when there is one. A reason with no words here draws as stored.
fn reason_words(reason: &str) -> String {
    let (head, last) = reason.rsplit_once(' ').unwrap_or(("", reason));
    let (class, status) = match last.parse::<u16>() {
        Ok(status) => (head, Some(status)),
        Err(_) => (reason, None),
    };
    let words = match (class, status) {
        ("limit", _) | (_, Some(402)) => "limit used up",
        ("rateLimited", _) | (_, Some(429)) => "rate limit",
        ("unauthorized", _) | (_, Some(401)) => "not signed in",
        (_, Some(403)) => "not allowed",
        (_, Some(404)) => "not found",
        (_, Some(408 | 504 | 524)) => "timed out",
        (_, Some(413)) => "too large",
        (_, Some(503 | 529)) => "overloaded",
        ("client", _) => "request refused",
        ("server", _) => "server error",
        ("transport", _) => "connection failed",
        ("provider", _) => "provider error",
        ("aborted", _) => "cancelled",
        ("error", _) => "failed",
        _ => return reason.to_owned(),
    };
    status.map_or_else(|| words.to_owned(), |status| format!("{status} {words}"))
}

/// The cells of the ACCOUNTS name column, the space after the name included.
const NAME_W: usize = 14;

/// An OpenCode account with a window showing this percent used is used up and draws one line.
const USED_UP_PCT: u32 = 100;

/// One account: its limit rows (none when only a balance reading names it), and those with a percent (with that
/// fraction), short windows first.
struct Account<'a> {
    provider: &'a str,
    account: &'a str,
    limits: &'a [PlanLimit],
    windows: Vec<(&'a PlanLimit, f64)>,
}

/// ACCOUNTS rows: every account with a limit row or a balance reading, ordered by provider and account (the caller
/// orders `limits` the same way and by window, so one account's windows are adjacent). Each provider opens with a provider
/// label row, with a blank spacer row before every group after the first. An account's windows take one line each,
/// the first after its name and the rest under a blank name: tag, gauge, percent (4), ` ↻` (2) and reset (6). All
/// accounts share the tag and gauge widths, and the gauge takes what is left so the line ends at `w`. Below them come the forecast of windows that run out before they reset, then the stored balance reading that
/// names the account, each with its age (`balance -` for openrouter and deepseek with none) and the account's failure note (the window
/// text of a row with no percent, never drawn for those two), all wrapped. An `opencode` account with no failure note
/// with a window showing 100% used draws one line in place of its window and forecast lines: name, 100% and the latest
/// reset of the windows showing 100%.
fn account_rows(th: &Theme, limits: &[PlanLimit], balances: &[BalanceLine], w: usize, now_ms: i64) -> Vec<Row> {
    let mut accounts: Vec<Account<'_>> = limits
        .chunk_by(|a, b| a.provider == b.provider && a.account == b.account)
        .map(|limits| {
            let mut windows: Vec<_> = limits.iter().filter_map(|limit| limit.used.map(|used| (limit, used))).collect();
            windows.sort_by_key(|(limit, _)| match window_tag(&limit.window) {
                "5h" | "rolling" => 0,
                "wk" | "7d" => 1,
                "monthly" => 2,
                _ => 3,
            });
            Account { provider: &limits[0].provider, account: &limits[0].account, limits, windows }
        })
        .collect();
    // One reading can cover several accounts; each gets its own row.
    for line in balances {
        for account in &line.accounts {
            if !accounts.iter().any(|seen| seen.provider == line.provider && seen.account == account) {
                accounts.push(Account { provider: &line.provider, account, limits: &[], windows: Vec::new() });
            }
        }
    }
    accounts.sort_by(|a, b| {
        plan_quota::provider_order(a.provider, b.provider).then_with(|| a.account.cmp(b.account))
    });
    let longest_tag = |short: bool| {
        let windows = accounts.iter().flat_map(|account| &account.windows);
        windows.map(|(limit, _)| drawn_tag(&limit.window, short).chars().count()).max().unwrap_or(0)
    };
    // The full tags when they leave a gauge of 8 cells, else the short ones. Besides the name, the tag and the
    // gauge a window line takes 14 cells: a space each side of the gauge, the percent, ` ↻` and the reset.
    let short = w.saturating_sub(NAME_W + longest_tag(false) + 14) < 8;
    let tag_w = longest_tag(short);
    // A panel too narrow for a line with no gauge (one space less) takes the cells from the name.
    let name_w = NAME_W.min(w.saturating_sub(tag_w + 13));
    let free = w.saturating_sub(name_w);
    let gauge = free.saturating_sub(tag_w + 14);

    let mut rows = Vec::new();
    let mut provider = None;
    for account in &accounts {
        if provider != Some(account.provider) {
            provider = Some(account.provider);
            provider_head(th, account.provider, &mut rows);
        }
        let name = if account.account.is_empty() {
            account.provider.to_owned()
        } else {
            plan_quota::drawn_account(account.account)
        };
        let balance = account.provider == "openrouter" || account.provider == "deepseek";
        let note = account
            .limits
            .iter()
            .find(|limit| limit.used.is_none() && limit.window != "n/a")
            .map(|limit| limit.window.as_str())
            .filter(|_| !balance);
        let (name, name_style) = match note {
            Some(_) => (format!("✗ {name}"), th.bold(Slot::StFail)),
            None => (name, th.fg(provider_slot(account.provider))),
        };
        // The first row of an account carries its name; the rows after it start with a blank name column.
        let mut first = true;
        let mut lead = || {
            let text = if std::mem::take(&mut first) { name.as_str() } else { "" };
            Row::new().s(fit(text, name_w.saturating_sub(1)), name_style).sp(name_w.min(1))
        };
        let start = rows.len();
        let percent = |used: f64| (used.clamp(0.0, 1.0) * 100.0).round() as u32;
        let collapsed = account.windows.iter().map(|(_, used)| percent(*used)).max().filter(|&top| {
            account.provider == "opencode" && note.is_none() && top >= USED_UP_PCT
        });
        if let Some(top) = collapsed {
            // The percent keeps the column it has on a window line, 12 cells before the end.
            let mut row = lead().sp(free.saturating_sub(12)).s(rfit(&format!("{top}%"), 4), th.bold(heat(top)));
            let latest = account
                .windows
                .iter()
                .filter(|(_, used)| percent(*used) >= USED_UP_PCT)
                .try_fold(i64::MIN, |latest, (limit, _)| Some(latest.max(secs_to_reset(limit, now_ms)?)));
            let reset = latest.map_or_else(|| "-".to_owned(), reset_cell);
            row = row.s(format!(" ↻{}", fit(&reset, 6)), th.fg(Slot::Faint));
            rows.push(row);
        }
        // A collapsed account draws no window line and no forecast.
        let windows = if collapsed.is_some() { &[][..] } else { &account.windows[..] };
        for (limit, used) in windows {
            let pct = percent(*used);
            let reset = secs_to_reset(limit, now_ms).map_or_else(|| "-".to_owned(), reset_cell);
            let mut row = lead().s(fit(drawn_tag(&limit.window, short), tag_w), th.fg(Slot::Label)).sp(1);
            if gauge > 0 {
                row = row.join(bar(th, pct, gauge, heat(pct))).sp(1);
            } else {
                // At one cell over the gauge-less line, that cell is a space.
                row = row.sp(free.saturating_sub(tag_w + 13));
            }
            rows.push(
                row.s(rfit(&format!("{pct}%"), 4), th.bold(heat(pct)))
                    .s(format!(" ↻{}", fit(&reset, 6)), th.fg(Slot::Faint)),
            );
        }

        let forecast: Vec<String> = windows
            .iter()
            .filter_map(|(limit, _)| {
                let runs_out = limit.runs_out.as_deref().filter(|text| text.starts_with("out"))?;
                Some(format!("{} {runs_out}", window_tag(&limit.window)))
            })
            .collect();
        for text in wrap_parts(&forecast, " · ", free, free) {
            rows.push(lead().s(text, th.fg(Slot::MeterWarm)));
        }
        let mut tails: Vec<(String, Style)> = balances
            .iter()
            .filter(|line| line.provider == account.provider && line.accounts.iter().any(|name| name == account.account))
            .map(|line| {
                // The reading's own age, as classic writes it: a stored reading outlives its account and its polling.
                let age = crate::ui::tabs::agent_subscribe::age(chrono::DateTime::from_timestamp_millis(line.observed_at_ms));
                let text = if line.unit == "usd" {
                    format!("balance ${:.2} ({age})", line.remaining)
                } else {
                    format!("balance {:.0} {} ({age})", line.remaining, line.unit)
                };
                (text, th.fg(Slot::Body))
            })
            .collect();
        if balance && tails.is_empty() {
            tails.push(("balance -".to_owned(), th.fg(Slot::Body)));
        }
        if let Some(note) = note {
            tails.push((format!("✗ {note}"), th.bold(Slot::StFail)));
        }
        for (tail, tail_style) in &tails {
            let words: Vec<&str> = tail.split_whitespace().collect();
            for text in wrap_parts(&words, " ", free, free) {
                rows.push(lead().s(text, *tail_style));
            }
        }
        if rows.len() == start {
            rows.push(lead());
        }
    }
    rows
}

/// The short tag a window draws for a window id. The OpenCode ids each keep a tag of their own, so one account's
/// three OpenCode windows read apart; any other id draws as stored.
fn window_tag(window: &str) -> &str {
    match window {
        "weekly" | "seven_day" | "opencode_weekly" => "wk",
        "opencode_rolling" => "rolling",
        "opencode_monthly" => "monthly",
        other => other,
    }
}

/// The tag as drawn: `short` writes `rolling` as `roll` and `monthly` as `mo`.
fn drawn_tag(window: &str, short: bool) -> &str {
    match window_tag(window) {
        "rolling" if short => "roll",
        "monthly" if short => "mo",
        tag => tag,
    }
}

/// The seconds from now to `resets_at`, when the feed carries one.
fn secs_to_reset(limit: &PlanLimit, now_ms: i64) -> Option<i64> {
    let reset = limit.resets_at.as_deref()?.parse::<i64>().ok()?;
    Some(reset.saturating_sub(now_ms / 1000))
}

/// The time to reset in at most 6 cells: `now`, `<1m`, `48m`, `2h14m`, `5d 1h`, `25d`.
fn reset_cell(left_secs: i64) -> String {
    if left_secs <= 0 {
        return "now".to_owned();
    }
    if left_secs < 60 {
        return "<1m".to_owned();
    }
    let (days, hours, minutes) = (left_secs / 86_400, left_secs % 86_400 / 3_600, left_secs % 3_600 / 60);
    match (days, hours) {
        (10.., _) => format!("{days}d"),
        (1.., _) => format!("{days}d{hours:>2}h"),
        (_, 1..) => format!("{hours}h{minutes:02}m"),
        _ => format!("{minutes}m"),
    }
}

/// The reset text of the classic Usage tab: the feed's run-out text when it has one, else the time left to
/// `resets_at` (seconds) or to `runs_out_ms`. `-` when neither is known.
pub(crate) fn reset_text(limit: &PlanLimit, now_ms: i64) -> String {
    if let Some(runs_out) = &limit.runs_out {
        return runs_out.clone();
    }
    let left_secs = secs_to_reset(limit, now_ms).or_else(|| limit.runs_out_ms.map(|ms| ms.saturating_sub(now_ms) / 1000));
    left_secs.map_or_else(|| "-".to_owned(), resets_in)
}

/// The classic Usage tab's reset wording (`human_reset_at` in `ui/tabs/usage_balance.rs`, private there): `reset now`,
/// `resets in <1m`, `resets in 3h 2m`, `resets in 2d 9h`.
fn resets_in(left_secs: i64) -> String {
    if left_secs <= 0 {
        return "reset now".to_owned();
    }
    if left_secs < 60 {
        return "resets in <1m".to_owned();
    }
    let (days, hours, minutes) = (left_secs / 86_400, left_secs % 86_400 / 3_600, left_secs % 3_600 / 60);
    if days > 0 {
        format!("resets in {days}d {hours}h")
    } else if hours > 0 {
        format!("resets in {hours}h {minutes}m")
    } else {
        format!("resets in {minutes}m")
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

/// The mock's heat slot for a window percent. Same thresholds as `mock_design::heat`, which is private there.
fn heat(pct: u32) -> Slot {
    if pct >= 85 {
        Slot::MeterHot
    } else if pct >= 60 {
        Slot::MeterWarm
    } else {
        Slot::MeterOk
    }
}

/// An ACCOUNTS row's colour from its provider. Same mapping as `mock_design::provider_slot`, which is private there.
fn provider_slot(provider: &str) -> Slot {
    match provider {
        "anthropic" | "claude" => Slot::ProvAnthropic,
        "openai" | "codex" => Slot::ProvOpenai,
        "opencode" => Slot::ProvOpencode,
        "openrouter" => Slot::ProvOpenrouter,
        _ => Slot::Label,
    }
}

fn k(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), format_tokens_u64)
}

/// A token count as the classic Usage tab prints it (`format_tokens_u64` in `ui/tabs/usage.rs`, private there):
/// `500`, `12.3k`, `50.0k`, `1.2M`, `3.4B`.
fn format_tokens_u64(value: u64) -> String {
    if value >= 1_000_000_000 {
        format!("{:.1}B", value as f64 / 1e9)
    } else if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1e6)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}
