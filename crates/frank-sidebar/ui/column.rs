use std::sync::Mutex;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::ui::{devices, kit, lane_detail, plan_quota, strip, tabs, theme};

// `panel_data::usage_db` is the usage store the Usage tab reads (`tabs::usage::cached_snapshot`).
use crate::panel_data::usage_db::{self, UsageSnapshot};

const ACCENT: Style = Style::new().fg(Color::Cyan);
const BORDER: Style = Style::new().fg(Color::Rgb(0x80, 0x80, 0x80));

const DIVIDER_GLYPH: &str = "│";
const FOOTER_SEP: &str = " · ";

/// The footer row's items, drawn under every non-Rows tab. Empty, no tab draws a footer.
static PANEL_FOOTER: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Sets the footer row under every non-Rows tab: the keys the chat's keymap binds, one item
/// per key. An empty list draws no footer.
pub fn set_panel_footer(items: Vec<String>) {
    *PANEL_FOOTER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = items;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColumnLayout {
    pub chat: Rect,
    pub info: Rect,
    pub footer: Rect,
}

/// Draw the chat/panel boundary for a visible side-by-side panel.
pub fn render_chat_divider(frame: &mut Frame<'_>, columns: ColumnLayout, focused: bool) {
    if columns.info.width == 0 || columns.info.x <= columns.chat.x + columns.chat.width {
        return;
    }
    let divider = Rect::new(columns.chat.x + columns.chat.width, columns.chat.y, 1, columns.chat.height);
    draw_divider(frame, divider, focused);
}

/// The focused border uses the focus accent, remapped with the rest of the panel. Without `panel.focusMark`,
/// retain the built-in accent and border styles.
pub(super) fn divider_style(focused: bool) -> Style {
    if theme::current().focus_accent.is_none() {
        if focused { ACCENT } else { BORDER }
    } else if focused {
        Style::new().fg(theme::DIVIDER_KEY_FOCUS)
    } else {
        Style::new().fg(theme::DIVIDER_KEY_DIM)
    }
}

pub(super) fn draw_divider(frame: &mut Frame<'_>, divider: Rect, focused: bool) {
    frame.render_widget(Paragraph::new(vec![Line::from(DIVIDER_GLYPH); divider.height as usize]).style(divider_style(focused)), divider);
}

/// Whether the tab draws the whole area itself, strip included: Home, and the redesign tabs it covers.
fn draws_whole_area(active_tab: usize) -> bool {
    strip::builtin_id_at(active_tab)
        .is_some_and(|id| id == "home" || (strip::is_redesign() && crate::ui::redesign::covers(id)))
}

/// How the column's rect splits under the strip and its rule. Drawing and `tab_body_area` both read it.
struct ColumnRows {
    /// The rows of the active tab's own content.
    body: Rect,
    /// The status rows over the body of a `Rows` tab.
    status: Option<StatusRows>,
    /// The footer row under the body of a non-`Rows` tab, with its items.
    footer: Option<(Rect, Vec<String>)>,
}

/// A tab whose face is `Rows` carries the redesign's status rows directly under the rule and no footer (it paints
/// nothing native, so the footer would only be cloned and never needed). Every other face has its body directly
/// under the rule, over the footer. A tab that draws the whole area itself has neither: its body is all the rows
/// under the rule.
fn column_rows(area: Rect, active_tab: usize) -> ColumnRows {
    let under_rule = crate::ui::redesign::body_area(area);
    let (body, status, footer) = if draws_whole_area(active_tab) {
        (under_rule, None, None)
    } else if strip::face_at(active_tab) == Some(strip::ColumnFace::Rows) {
        let (body, status) = body_and_status(under_rule);
        (body, status, None)
    } else {
        let (body, footer) = body_and_footer(under_rule);
        (body, None, footer)
    };
    ColumnRows { body, status, footer }
}

/// The rows of `area` the active tab's own content gets: not the strip, the rule, the status rows or the footer.
pub fn tab_body_area(area: Rect, active_tab: usize) -> Rect {
    column_rows(area, active_tab).body
}

/// Render the tab strip and the active tab inside the info-column rectangle. A tab
/// whose face is `Rows` draws no body here: its body area is returned for the caller to paint, after the recolour.
pub fn render(frame: &mut Frame<'_>, area: Rect, active_tab: usize) -> Option<Rect> {
    lane_detail::clear_agents_split_regions();
    if area.width == 0 || area.height == 0 {
        return None;
    }
    if draws_whole_area(active_tab) {
        tabs::render(frame, area, active_tab);
        return None;
    }
    let rows = column_rows(area, active_tab);
    draw_head(frame, area, active_tab);
    draw_status_strip(frame, rows.status);
    if strip::face_at(active_tab) == Some(strip::ColumnFace::Rows) {
        return Some(rows.body);
    }
    tabs::render(frame, rows.body, active_tab);
    draw_footer(frame, rows.footer);
    None
}

/// Render the tab strip and the active tab on the live path. A tab whose face is `Rows` draws no
/// body here: its body area is returned for the caller to paint, after the recolour.
pub fn render_live(frame: &mut Frame<'_>, area: Rect, active_tab: usize) -> Option<Rect> {
    lane_detail::clear_agents_split_regions();
    if area.width == 0 || area.height == 0 {
        return None;
    }
    if draws_whole_area(active_tab) {
        tabs::render_live(frame, area, active_tab);
        return None;
    }
    let rows = column_rows(area, active_tab);
    draw_head(frame, area, active_tab);
    draw_status_strip(frame, rows.status);
    if strip::face_at(active_tab) == Some(strip::ColumnFace::Rows) {
        return Some(rows.body);
    }
    tabs::render_live(frame, rows.body, active_tab);
    draw_footer(frame, rows.footer);
    None
}

/// The strip on the first row of `area` and a rule row under it. Both `render` and `render_live` come through
/// here, so both paths show it. Under the redesign the rule is the mock's, with the active tab's segment lit.
fn draw_head(frame: &mut Frame<'_>, area: Rect, active_tab: usize) {
    strip::render(frame, Rect { height: 1, ..area }, active_tab);
    if strip::is_redesign() {
        crate::mock_design::with_docked_theme(|th| {
            crate::mock_design::paint_screen_rule(frame.buffer_mut(), th, area, active_tab);
        });
        return;
    }
    let under_strip = Rect { y: area.y.saturating_add(1), height: area.height.saturating_sub(1), ..area };
    // The rule takes the row under the strip, styled as `render_chat_divider` styles the unfocused divider.
    let rule = Rect { height: under_strip.height.min(1), ..under_strip };
    let rule_style = if theme::current().focus_accent.is_none() {
        BORDER
    } else {
        Style::new().fg(theme::DIVIDER_KEY_DIM)
    };
    frame.render_widget(Paragraph::new(Line::from(Span::styled("─".repeat(usize::from(area.width)), rule_style))), rule);
}

/// One status field: its label and value spans. A zero count is dim and a non-zero one plain, so an all-zero
/// row reads as quiet rather than empty (mock.py:118-131); a field with no source never reaches here.
type StatusField = Vec<Span<'static>>;

fn status_field(icon: &str, label: &str, value: String, active: bool) -> StatusField {
    let mut style = Style::default();
    if !active {
        style = style.add_modifier(Modifier::DIM);
    }
    vec![Span::raw(format!("{icon}{label} ")), Span::styled(value, style)]
}

fn status_count(icon: &str, label: &str, count: usize) -> StatusField {
    status_field(icon, label, count.to_string(), count > 0)
}

/// Join `fields` with `SEP`, dropping whole trailing fields (with `…`) until they fit `width` cells.
/// The plain-string fitting `kit::fit_fields` cannot style a zero count dim, so the fit is done per field.
fn fit_status_fields(fields: &[StatusField], sep: &str, width: usize) -> Line<'static> {
    let field_width = |field: &StatusField| field.iter().map(|span| kit::cell_width(&span.content)).sum::<usize>();
    let sep_width = kit::cell_width(sep);
    let joined = |kept: usize| -> (Vec<Span<'static>>, usize) {
        let mut spans = Vec::new();
        let mut cells = 0;
        for (index, field) in fields[..kept].iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(sep.to_owned()));
                cells += sep_width;
            }
            cells += field_width(field);
            spans.extend(field.iter().cloned());
        }
        (spans, cells)
    };
    if fields.is_empty() || width == 0 {
        return Line::from("");
    }
    let (spans, cells) = joined(fields.len());
    if cells <= width {
        return Line::from(spans);
    }
    for kept in (1..fields.len()).rev() {
        let (mut spans, cells) = joined(kept);
        if cells + 1 <= width {
            spans.push(Span::raw("…"));
            return Line::from(spans);
        }
    }
    let mut spans = fields[0].clone();
    let text: String = spans.iter().flat_map(|span| span.content.chars()).collect();
    let clipped = kit::clip(&text, width);
    spans = vec![Span::styled(clipped, spans.first().map(|span| span.style).unwrap_or_default())];
    Line::from(spans)
}

/// The status rows' rect and the fields of each row drawn in it.
type StatusRows = (Rect, Vec<Vec<StatusField>>);

/// The rows under the two status rows of a `Rows` face, and those status rows. A row whose fields have no
/// source at all draws nothing and takes no row, so the strip is never a blank or zero-filled lie:
/// the flow row is omitted whole when nothing sources it, and the people row follows it.
fn body_and_status(area: Rect) -> (Rect, Option<StatusRows>) {
    let mut rows: Vec<Vec<StatusField>> = [people_fields(), flow_fields()].into_iter().filter(|fields| !fields.is_empty()).collect();
    rows.truncate(usize::from(area.height));
    if rows.is_empty() {
        return (area, None);
    }
    let drawn = rows.len() as u16;
    let body = Rect { y: area.y.saturating_add(drawn), height: area.height - drawn, ..area };
    (body, Some((Rect { height: drawn, ..area }, rows)))
}

/// Draws each status row's fields, fitted to the row's width.
fn draw_status_strip(frame: &mut Frame<'_>, status: Option<StatusRows>) {
    let Some((area, rows)) = status else {
        return;
    };
    let lines: Vec<Line<'static>> = rows.iter().map(|fields| fit_status_fields(fields, "  ", usize::from(area.width))).collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// The people row's fields, in the mock's order (`⚑you ◐stuck ↻loop ■blocked ✓ready +run`). `you` and `run`
/// are omitted: they need the agents feed's node tree (`Node`, `node_state`, `agent_subscribe::cached_nodes`
/// are `pub(super)` in `tabs`), unreachable from `column.rs` without new feed plumbing, and a `WaitingUser`
/// count needs the panel wire's activity field, which the sidebar feed never carries (`grep WaitingUser
/// crates/frank-sidebar` → no matches). `stuck` and `loop` have no flag source in any sidebar store.
/// `blocked` and `ready` are the unit counts `tabs::agents::pipeline_counts` gives, the same summary the
/// Units tab headings count — a published feed's true zero draws dim, an unpublished one draws nothing.
fn people_fields() -> Vec<StatusField> {
    let mut fields = Vec::new();
    if let Some((blocked, ready)) = tabs::agents::pipeline_counts() {
        fields.push(status_count("■", "blocked", blocked));
        fields.push(status_count("✓", "ready", ready));
    }
    fields
}

/// The flow row's fields: `slots` (gate slots in use over total, summed over the devices this host
/// reports), `spend` (today's cost) and `wk` (the week window's largest used share). `master` and the
/// land rate have no sidebar-local source, so they are omitted. A field with no reading is absent.
fn flow_fields() -> Vec<StatusField> {
    let mut fields = Vec::new();
    if let Some((used, total)) = status_gate_slots() {
        fields.push(status_field("▣", "slots", format!("{used}/{total}"), used > 0));
    }
    if let Some(spend) = status_spend() {
        fields.push(status_field("$", "spend", spend, true));
    }
    if let Some(wk) = status_week_used() {
        fields.push(status_field("◷", "wk", format!("{:.0}%", wk * 100.0), wk > 0.0));
    }
    fields
}

/// `(gate slots in use, gate slots total)` summed over every device report the devices cache holds.
/// `None` when no device reports slots: an unreported total is not a zero.
fn status_gate_slots() -> Option<(u32, u32)> {
    let snapshots = devices::cache()?.snapshot_now();
    let mut totals = (0u32, 0u32);
    let mut reported = false;
    for snapshot in &snapshots {
        if let Some(report) = &snapshot.report
            && let Some((used, total)) = report.gate_slots
        {
            reported = true;
            totals.0 = totals.0.saturating_add(used);
            totals.1 = totals.1.saturating_add(total);
        }
    }
    reported.then_some(totals)
}

/// Today's spend as the Usage tab draws it: the CPA Manager snapshot's today cost when one is published,
/// else the usage snapshot's `cost_usd` total. `None` while neither store has published or no call priced.
fn status_spend() -> Option<String> {
    if let Some(snapshot) = crate::cpamp::shared()
        && let Some(cost) = snapshot.today.cost_usd
    {
        return Some(spend_text(cost));
    }
    // The Usage tab's snapshot (`tabs::usage::cached_snapshot`): `let snapshot = usage_db::snapshot(&usage_db::start(None))`.
    // `start` is a get-or-init of the process-wide loader, so this read does no fresh IO. Totals this session's
    // own priced calls, so the figure is a real spend with a real source; absent until the dump loads.
    let snapshot: std::sync::Arc<UsageSnapshot> = usage_db::snapshot(&usage_db::start(None));
    if !snapshot.loaded || snapshot.dump.requests.is_empty() {
        return None;
    }
    let mut priced = false;
    let mut total = 0.0f64;
    for row in &snapshot.dump.requests {
        if let Some(cost) = row.fields.get("cost_usd").and_then(|value| value.as_f64()) {
            total += cost;
            priced = true;
        }
    }
    priced.then(|| spend_text(total))
}

/// The Usage tab's cost format (`tabs/usage.rs::cost_text`): two decimals from a cent up, four below.
fn spend_text(usd: f64) -> String {
    if usd >= 0.01 { format!("${usd:.2}") } else { format!("${usd:.4}") }
}

/// The largest used share among the week-window plan limits. The docked chat publishes `weekly`
/// (`frank_archive::accounts::usage::window_label` for `seven_day`, via `publish_limits`); the vendored
/// standalone parser labels the same window `7d`. `None` when no
/// limit published or none of them is a week window.
fn status_week_used() -> Option<f64> {
    let plan_quota::PlanLimitSource::Fixed(limits) = plan_quota::current_source() else {
        return None;
    };
    limits
        .iter()
        .filter(|limit| limit.window.eq_ignore_ascii_case("7d") || limit.window.eq_ignore_ascii_case("weekly"))
        .filter_map(|limit| limit.used)
        .reduce(f64::max)
}

/// The body rect and, for any non-Rows tab with a footer text set, the footer row under it.
fn body_and_footer(body: Rect) -> (Rect, Option<(Rect, Vec<String>)>) {
    let items = PANEL_FOOTER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    if items.is_empty() || body.height == 0 {
        return (body, None);
    }
    let rows = body.height - 1;
    (Rect { height: rows, ..body }, Some((Rect { y: body.y.saturating_add(rows), height: 1, ..body }, items)))
}

/// Draws the footer's items dim on its row; a row too narrow for them drops whole items from the right.
fn draw_footer(frame: &mut Frame<'_>, footer: Option<(Rect, Vec<String>)>) {
    let Some((row, items)) = footer else {
        return;
    };
    let line = Line::from(Span::styled(
        kit::fit_fields(&items, FOOTER_SEP, usize::from(row.width)),
        Style::default().fg(Color::Indexed(250)).add_modifier(Modifier::DIM),
    ));
    frame.render_widget(Paragraph::new(line), row);
}

