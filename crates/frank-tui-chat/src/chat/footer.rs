//! The footer row under the input box. The config's `segments` list picks the segments and their
//! order. A segment with nothing to show draws nothing, and the separator goes only between the
//! segments that draw. A row wider than the area gives up the context bar first, then drops
//! segments from the end of the list. The model gives up its tail, ending in an ellipsis, before
//! the segment after it drops. A count or rate is never cut while another segment remains.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_segmentation::UnicodeSegmentation;

pub(crate) use super::footer_text::elapsed_text;
use super::footer_text::{duration_text, rate_text, session_total_text};
pub use super::footer_text::usd_text;
use super::look::Look;
use frank_fmt::text::fill;
use frank_tui::utils::visible_width;

/// Marks a row cut short to fit. It marks the cut, not content, so it is not a config key.
const ELLIPSIS: &str = "…";

/// What the footer shows for one frame. `ChatState::footer` fills it; the painter only reads it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FooterData {
    pub busy: bool,
    /// Index into the spinner frames, reduced modulo their count when drawn.
    pub spinner_frame: usize,
    /// Index into the spinner frames for the activity slot, reduced modulo their count when drawn. Its own counter, so the slot animates on its own timer.
    pub activity_frame: usize,
    /// Live seconds while a turn runs; `None` while idle.
    pub elapsed_secs: Option<u64>,
    /// The model as `provider/id`.
    pub model: String,
    pub reasoning: Option<String>,
    /// The context segment's counts and their text. `None` with no reply tokens or a zero limit.
    pub ctx: Option<ContextCounts>,
    pub cost_nano: Option<i64>,
    /// Last finished reply: first token minus request start. `None` when a stamp is missing or out of order.
    pub ttft_ms: Option<u64>,
    /// Input tokens per second over the same window as `ttft_ms`. `None` when either is unknown.
    pub prefill_tps: Option<f64>,
    /// Output tokens per second over first token to done. `None` when unknown or a 0 ms window.
    pub decode_tps: Option<f64>,
    /// Output tokens per second over request start to done.
    pub total_tps: Option<f64>,
    /// The git state of the working tree. `None` outside a repository.
    pub git: Option<GitStatus>,
    /// Whether plan mode is on.
    pub plan: bool,
    /// The `/loop` status text, ready to draw. `None` while no loop is active.
    pub loop_label: Option<String>,
    /// The goal status text, ready to draw. `None` while no goal is on the session.
    pub goal_label: Option<String>,
    /// The daemon link text, ready to draw. `None` while the chat is attached.
    pub daemon_label: Option<String>,
    /// Running daemon sessions, drawn when `daemon_label` is `None`. `None` or zero hides it.
    pub daemon_activity: Option<usize>,
    /// The configured delegation level and where it came from. `None` draws nothing.
    pub delegation: Option<DelegationView>,
    /// Whether the session has been sent `/orchestrate`.
    pub orchestrated: bool,
    /// The lane pool's counts and verdict. `None` draws nothing.
    pub pool: Option<PoolCounts>,
    /// The background activities running right now, one per kind, in drawing order. Empty draws
    /// nothing.
    pub activities: Vec<FooterActivity>,
    /// The activity the slot shows is `shown_activity(activities, activity_index)`: the slot moves on
    /// to the next one as this index advances.
    pub activity_index: usize,
    /// The profile the session runs. `None` until the chat has asked the daemon for it.
    pub profile: Option<String>,
    /// The open child session's marker. `None` when no child session is open.
    pub child: Option<ChildFooter>,
    /// The vim mode and half-typed command, ready to draw. `None` while `tui.vimMode` is off.
    pub vim_label: Option<String>,
    /// The session's name, ready to draw. `None` draws nothing.
    pub session: Option<String>,
    /// The usage window's reading. `None` draws nothing.
    pub usage: Option<UsageReading>,
    /// Running subagent lanes. Zero draws nothing.
    pub lanes: usize,
    /// The local clock as `HH:MM`, filled by the mode. `None` draws nothing.
    pub clock: Option<String>,
    /// The session tabs, in drawing order (project first under scope all). Empty draws nothing.
    pub tabs: Vec<TabInfo>,
    /// The session's running token total and cache hit share, for the redesign footer's `Σ`
    /// segment. `None` draws nothing.
    pub session_tokens: Option<SessionTokens>,
}

/// The session's running token total and cache hit share, for the redesign footer's `Σ` segment.
/// `ChatState::footer` (crates/frank-chat-state/src/state/footer.rs) fills it from the session's call rows.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTokens {
    /// The session's total text, already put through `format_tokens`.
    pub total_text: String,
    /// Cache hit percentage over the session's prompt, when the prompt total was non-zero.
    pub cache_percent: Option<f64>,
}

/// The busy row's live figures. `ChatState::live_row` (crates/frank-chat-state/src/state/footer.rs)
/// fills them and `status_line` draws them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRow {
    /// What the turn is doing. `None` before its first token.
    pub work: Option<LiveWork>,
    /// What the turn and this chat's lanes spent since the turn began, in nano-USD. `None` until
    /// some of it has a price.
    pub cost_nano: Option<i64>,
    /// How long the oldest running lane of this chat has run. `None` when none runs.
    pub oldest_lane_secs: Option<u64>,
}

/// The counts in the busy row, with their digits already grouped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveWork {
    /// The running turn's own reply.
    Reply {
        /// The turn's output tokens so far.
        tokens: String,
        /// Whether part of `tokens` is an estimate from streamed characters.
        estimated: bool,
        /// Tokens per second, oldest first; the last one is the current rate. Empty between replies.
        rates: Vec<u64>,
    },
    /// The running children a `task` or `hub` call waits beside.
    Lanes {
        running: usize,
        /// Their total tokens. `None` until the daemon reports some.
        tokens: Option<String>,
    },
}

/// The delegation level the session runs at, and the layer it came from (`builtin`, `global`,
/// `project` or `profile:<name>`). `delegation_format` prints both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationView {
    pub level: String,
    pub source: String,
}

/// The running lanes by type, the waiting ones among them, and the admission verdict. The counts are
/// the same ones the side panel and `frank status` show. `Ok` is go, `Err` holds the reason the pool
/// is held, `None` is not known yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolCounts {
    pub running: frank_fmt::Running,
    pub verdict: Option<Result<(), String>>,
}

/// The usage window's reading: its label, how much of it is used, and when it resets when the feed
/// says so. `window`, `percent` and `resets` are the busiest window; `bars` has every active window
/// and `plan` the plan's name.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageReading {
    /// The window's label as the feed names it, printed before the percent.
    pub window: String,
    /// Percent of the window used, 0 to 100.
    pub percent: f64,
    pub resets: Option<String>,
    /// One bar per active window, in the feed's order.
    pub bars: Vec<UsageBar>,
    /// The plan's name, `None` when no plan applies today.
    pub plan: Option<String>,
}

/// One usage window's bar: its label and the percent of it used, 0 to 100.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageBar {
    pub label: String,
    pub percent: f64,
}

/// The context segment's two counts: the numbers for the bar, the percentage and the over mark, and
/// the text `used` and `limit` print through `context_format`. `ChatState::footer` fills both texts with
/// `format_tokens`, so the footer reads the same bands the task card does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCounts {
    pub used: u64,
    pub limit: u64,
    pub used_text: String,
    pub limit_text: String,
}

/// The working tree's git state, for the git segment. `ChatState::footer` fills it from the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatus {
    pub branch: String,
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
}

/// What one background activity is, as the activity segment names it. `Jobs` is this chat's own
/// background jobs, which the chat knows without the daemon's feed; the other three come from the
/// feed's `activities` section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    Update,
    Gate,
    Build,
    Jobs,
}

/// One background activity for the activity segment. `count` and `remote` are the build slots of
/// that kind and, of those, the ones running on the build machine; a landing gate's clippy or
/// test slot can be remote, so a Gate row can carry a remote count too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterActivity {
    pub kind: ActivityKind,
    pub count: usize,
    pub remote: usize,
    pub elapsed_secs: u64,
}

/// One session tab of the top bar: the session id it switches to, its label, its state and whether it
/// is the chat's current session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabInfo {
    pub session: String,
    pub label: String,
    pub state: TabState,
    pub current: bool,
}

/// A session tab's state: its glyph and colour follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabState {
    Running,
    Ask,
    Idle,
    /// A finished session the chat has not viewed since.
    Unread,
}

/// The open child session's marker: its label, its lane and seat (`None` drawn as `-`), its parent
/// and the key that goes back.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildFooter {
    pub label: String,
    pub lane: Option<String>,
    pub seat: Option<String>,
    pub parent: String,
    pub back_key: String,
}

/// One footer segment. The config's `segments` list names these by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    Spinner,
    Elapsed,
    Model,
    Context,
    Cost,
    Ttft,
    PrefillRate,
    DecodeRate,
    TotalRate,
    Git,
    /// The plan-mode state: the `plan_label` text while plan mode is on, nothing otherwise.
    Plan,
    /// The `/loop` status: `FooterData::loop_label` while a loop is active, nothing otherwise.
    Loop,
    /// The goal status: `FooterData::goal_label` while a goal is on the session, nothing otherwise.
    Goal,
    /// The background activities: update installs, landings, build slots and this chat's
    /// background jobs, one at a time in a fixed-width slot that rotates through them, each with the
    /// spinner, its elapsed time and its place as `n/m`. Nothing when none runs.
    Activity,
    /// The daemon link: `FooterData::daemon_label` while the chat has lost its daemon, else the
    /// running session count, nothing while none runs.
    Daemon,
    /// The configured delegation level: `FooterData::delegation` through
    /// `FooterLook::delegation_format`.
    Delegation,
    /// Whether `/orchestrate` was sent: `FooterData::orchestrated` through `orchestrate_on` or
    /// `orchestrate_off`.
    Orchestrate,
    /// The lane pool: `FooterData::pool` through `FooterLook::pool_format`, or `pool_format_one`
    /// when exactly one lane runs.
    Pool,
    /// The active profile: `FooterData::profile` through `FooterLook::profile_format`, nothing
    /// while the chat has not learned its profile.
    Profile,
    /// The open child session's marker: `FooterData::child` through `FooterLook::child_format`,
    /// nothing while no child session is open.
    Child,
    /// The vim mode and half-typed command: `FooterData::vim_label` while `tui.vimMode` is on,
    /// nothing otherwise.
    Vim,
    /// The session's name, `FooterData::session`.
    Session,
    /// The usage window's percent and reset, `FooterData::usage`.
    Usage,
    /// The running subagent lanes, `FooterData::lanes`, nothing at zero.
    Lanes,
    /// The gate row of the activities: a landing in progress.
    Landing,
    /// The build row of the activities: build slots running now.
    Build,
    /// The local clock, `FooterData::clock`.
    Clock,
    /// The session's token total and cache share, `FooterData::session_tokens`, nothing until
    /// the session has a call row.
    Tokens,
    /// The session tabs, `FooterData::tabs`: one module per tab in the top bar.
    Tabs,
}

/// Draws the footer on `area` and returns the activity slot's rect on it, `None` when the activity
/// segment draws nothing. An empty area draws nothing.
pub fn draw_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &FooterData,
    look: &Look,
) -> Option<Rect> {
    if area.width == 0 || area.height == 0 || look.footer.segments.is_empty() {
        return None;
    }
    let (line, slot) = footer_row(data, look, usize::from(area.width));
    frame.render_widget(Paragraph::new(line), area);
    // The row is `area` wide, so every column on it fits a u16.
    slot.map(|(column, width)| Rect::new(area.x + column as u16, area.y, width as u16, 1))
}

/// The footer row for `data`, cut to `width` columns, and the activity slot's column and width on
/// it. `None` for the slot when the activity segment draws nothing.
fn footer_row(
    data: &FooterData,
    look: &Look,
    width: usize,
) -> (Line<'static>, Option<(usize, usize)>) {
    let separator_width = visible_width(&look.theme.footer.segment_separator);
    // Under the redesign the row keeps a two-cell margin left and right, like its transcript.
    let margin = if look.redesign { 2 } else { 0 };
    let content_width = width.saturating_sub(margin * 2);
    let mut pieces = layout(data, look, look.theme.footer.bar_width_cells);
    if row_width(&pieces, separator_width) > content_width {
        pieces = layout(data, look, 0);
    }
    let separator = Style::default().fg(Color::Indexed(look.theme.footer.separator_colour));
    let pieces = fit(pieces, separator_width, content_width);
    // Under the redesign the context and session-total segments sit right, flush to the row's edge.
    // There is no cwd footer segment: `FooterData` carries the directory for neither git nor session.
    let (pieces, gap_before, gap) = if look.redesign {
        let (left, right): (Vec<Piece>, Vec<Piece>) = pieces
            .into_iter()
            .partition(|piece| !matches!(piece.segment, Segment::Context | Segment::Tokens));
        if right.is_empty() {
            (left, None, 0)
        } else {
            let left_width = row_width(&left, separator_width);
            let right_width = row_width(&right, separator_width);
            let gap = content_width.saturating_sub(left_width + right_width);
            let gap_before = left.len();
            (left.into_iter().chain(right).collect(), Some(gap_before), gap)
        }
    } else {
        (pieces, None, 0)
    };
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut slot = None;
    let mut column = margin;
    if margin > 0 {
        row.push(Span::raw(" ".repeat(margin)));
    }
    for (index, piece) in pieces.into_iter().enumerate() {
        if Some(index) == gap_before && gap > 0 {
            row.push(Span::raw(" ".repeat(gap)));
            column += gap;
        }
        if index > 0 && Some(index) != gap_before {
            row.push(Span::styled(
                look.theme.footer.segment_separator.clone(),
                separator,
            ));
            column += separator_width;
        }
        if piece.segment == Segment::Activity {
            slot = Some((column, piece.width));
        }
        column += piece.width;
        match piece.body {
            Body::Name(span) => row.push(span),
            Body::Figure(spans) => row.extend(spans),
        }
    }
    (Line::from(row), slot)
}

/// One piece of a segment's text and its colour, as `segment_text` returns it.
type TextPiece = (String, Option<Color>);

/// The laid-out segments for `data`, the context bar `bar_width` cells wide.
fn layout(data: &FooterData, look: &Look, bar_width: usize) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    for segment in look.footer.segments.iter().copied() {
        let Some(texts) = segment_text_at(segment, data, look, bar_width) else {
            continue;
        };
        let mut spans: Vec<Span<'static>> = texts
            .into_iter()
            .map(|text| span(segment, text, look))
            .collect();
        let body = match segment {
            Segment::Model => Body::Name(spans.swap_remove(0)),
            _ => Body::Figure(spans),
        };
        pieces.push(Piece::new(segment, body));
    }
    pieces
}

/// One text piece as a span. The model is drawn bold when `model_bold` is set.
pub(crate) fn span(segment: Segment, (text, colour): TextPiece, look: &Look) -> Span<'static> {
    let mut style = Style::default();
    if let Some(colour) = colour {
        style = style.fg(colour);
    }
    if segment == Segment::Model && look.theme.footer.model_bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    Span::styled(text, style)
}

/// The pieces `segment` draws on a row, each with its colour, or `None` when it has nothing to show.
/// The footer row and the top bar both draw from it. The context bar is `look.theme.footer.bar_width_cells` cells.
pub fn segment_text(
    segment: Segment,
    data: &FooterData,
    look: &Look,
) -> Option<Vec<(String, Option<Color>)>> {
    segment_text_at(segment, data, look, look.theme.footer.bar_width_cells)
}

/// `segment_text` with the context bar `bar_width` cells wide; the footer drops the bar to 0 when
/// the row is too narrow.
fn segment_text_at(
    segment: Segment,
    data: &FooterData,
    look: &Look,
    bar_width: usize,
) -> Option<Vec<TextPiece>> {
    let one = |text: String, index: u8| Some(vec![(text, Some(Color::Indexed(index)))]);
    match segment {
        Segment::Spinner => {
            if !data.busy || look.footer.spinner_frames.is_empty() {
                return None;
            }
            let frame = look
                .footer
                .spinner_frames
                .get(data.spinner_frame % look.footer.spinner_frames.len())?;
            one(frame.clone(), look.theme.footer.spinner_colour)
        }
        Segment::Elapsed => {
            let secs = data.elapsed_secs?;
            one(
                elapsed_text(secs, &look.footer),
                look.theme.footer.elapsed_colour,
            )
        }
        Segment::Model => {
            if data.model.is_empty() {
                return None;
            }
            let text = match data.reasoning.as_deref() {
                Some(level) if !level.is_empty() => fill(
                    &look.footer.model_level_format,
                    &[("model", &data.model), ("level", level)],
                ),
                _ => data.model.clone(),
            };
            one(text, look.theme.footer.model_colour)
        }
        Segment::Context => {
            let counts = data.ctx.as_ref()?;
            let text = context_text(counts, look, bar_width)?;
            one(text, context_colour(counts.used, counts.limit, look))
        }
        Segment::Cost => {
            let nano = data.cost_nano?;
            one(usd_text(nano, &look.footer), look.theme.footer.cost_colour)
        }
        Segment::Ttft => {
            let ms = data.ttft_ms?;
            let text = fill(
                &look.theme.footer.ttft_format,
                &[("value", &duration_text(ms, &look.footer))],
            );
            one(text, look.theme.footer.ttft_colour)
        }
        Segment::PrefillRate => {
            let text = fill(
                &look.theme.footer.prefill_rate_format,
                &[("value", &rate_text(data.prefill_tps?, &look.footer))],
            );
            one(text, look.theme.footer.prefill_rate_colour)
        }
        Segment::DecodeRate => {
            let text = fill(
                &look.theme.footer.decode_rate_format,
                &[("value", &rate_text(data.decode_tps?, &look.footer))],
            );
            one(text, look.theme.footer.decode_rate_colour)
        }
        Segment::TotalRate => {
            let text = fill(
                &look.theme.footer.total_rate_format,
                &[("value", &rate_text(data.total_tps?, &look.footer))],
            );
            one(text, look.theme.footer.total_rate_colour)
        }
        Segment::Git => {
            let spans = git_spans(data, look);
            (!spans.is_empty()).then_some(spans)
        }
        Segment::Plan => {
            if !data.plan {
                return None;
            }
            one(
                look.footer.plan_label.clone(),
                look.theme.footer.plan_colour,
            )
        }
        Segment::Loop => {
            let label = data.loop_label.as_ref()?;
            one(label.clone(), look.theme.footer.loop_colour)
        }
        Segment::Goal => {
            let label = data.goal_label.as_ref()?;
            one(label.clone(), look.theme.footer.goal_colour)
        }
        Segment::Activity => activity_slot(data, look),
        Segment::Daemon => {
            if let Some(label) = &data.daemon_label {
                return one(label.clone(), look.theme.footer.daemon_colour);
            }
            let sessions = data.daemon_activity.filter(|&sessions| sessions > 0)?;
            one(
                fill(
                    &look.footer.daemon_running_format,
                    &[("n", &sessions.to_string())],
                ),
                look.theme.footer.daemon_colour,
            )
        }
        Segment::Delegation => {
            let view = data.delegation.as_ref()?;
            one(
                fill(
                    &look.footer.delegation_format,
                    &[("level", &view.level), ("source", &view.source)],
                ),
                look.theme.footer.delegation_colour,
            )
        }
        Segment::Orchestrate => {
            let text = if data.orchestrated {
                &look.footer.orchestrate_on
            } else {
                &look.footer.orchestrate_off
            };
            one(text.clone(), look.theme.footer.orchestrate_colour)
        }
        Segment::Pool => {
            let counts = data.pool.as_ref()?;
            let verdict = match &counts.verdict {
                Some(Ok(())) => look.footer.pool_go.clone(),
                Some(Err(reason)) => {
                    fill(&look.footer.pool_hold_format, &[("reason", reason)])
                }
                None => look.footer.pool_unknown.clone(),
            };
            let format = if counts.running.total() == 1 {
                &look.footer.pool_format_one
            } else {
                &look.footer.pool_format
            };
            one(
                fill(
                    format,
                    &[
                        ("running", &counts.running.short()),
                        ("waiting", &counts.running.waiting.to_string()),
                        ("verdict", &verdict),
                    ],
                ),
                look.theme.footer.daemon_colour,
            )
        }
        Segment::Profile => {
            let name = data.profile.as_ref()?;
            one(
                fill(&look.footer.profile_format, &[("name", name)]),
                look.theme.footer.profile_colour,
            )
        }
        Segment::Child => {
            let child = data.child.as_ref()?;
            let text = fill(
                &crate::approval_row::drop_unbound(
                    &look.footer.child_format,
                    &[("back", &child.back_key)],
                ),
                &[
                    ("label", &child.label),
                    ("lane", child.lane.as_deref().unwrap_or("-")),
                    ("seat", child.seat.as_deref().unwrap_or("-")),
                    ("parent", &child.parent),
                    ("back", &child.back_key),
                ],
            );
            one(text, look.theme.footer.child_colour)
        }
        Segment::Vim => {
            let label = data.vim_label.as_ref()?;
            one(label.clone(), look.theme.footer.separator_colour)
        }
        Segment::Session => {
            let name = data.session.as_ref()?;
            one(name.clone(), look.theme.footer.profile_colour)
        }
        Segment::Usage => {
            let usage = data.usage.as_ref()?;
            let percent = usage.percent.round() as u64;
            let mut text = format!("{} {percent}%", usage.window);
            if let Some(resets) = &usage.resets {
                text.push_str(&format!(" {USAGE_RESETS}{resets}"));
            }
            one(text, context_colour(percent, 100, look))
        }
        Segment::Lanes => {
            if data.lanes == 0 {
                return None;
            }
            let noun = if data.lanes == 1 { "lane" } else { "lanes" };
            one(
                format!(
                    "{} {} {noun}",
                    spinner_frame(&look.footer.spinner_frames, data.activity_frame),
                    data.lanes
                ),
                look.theme.footer.activity_jobs_colour,
            )
        }
        Segment::Landing => {
            let activity = data
                .activities
                .iter()
                .find(|activity| activity.kind == ActivityKind::Gate)?;
            Some(vec![activity_text(activity, data, look)])
        }
        Segment::Build => {
            let activity = data
                .activities
                .iter()
                .find(|activity| activity.kind == ActivityKind::Build)?;
            Some(vec![activity_text(activity, data, look)])
        }
        Segment::Clock => {
            let clock = data.clock.as_ref()?;
            one(clock.clone(), look.theme.footer.elapsed_colour)
        }
        Segment::Tokens => {
            if !look.redesign {
                return None;
            }
            let tokens = data.session_tokens.as_ref()?;
            let text = session_total_text(&tokens.total_text, tokens.cache_percent);
            one(text, look.theme.footer.elapsed_colour)
        }
        Segment::Tabs => {
            let mut pieces: Vec<TextPiece> = Vec::new();
            for (index, (_, piece)) in tab_texts(data, look).into_iter().enumerate() {
                if index > 0 {
                    pieces.push((" ".to_owned(), None));
                }
                pieces.push(piece);
            }
            (!pieces.is_empty()).then_some(pieces)
        }
    }
}

/// Each tab's session id and its piece: the state glyph, then the label cut to `tab_label_width`.
/// The current tab takes `tab_current_colour`; the others take the colour of their state.
pub(super) fn tab_texts<'a>(data: &'a FooterData, look: &Look) -> Vec<(&'a str, TextPiece)> {
    let bar = &look.theme.topbar;
    data.tabs
        .iter()
        .map(|tab| {
            let (glyph, colour) = match tab.state {
                TabState::Running => (&bar.tab_running_glyph, bar.tab_colour),
                TabState::Ask => (&bar.tab_ask_glyph, bar.tab_ask_colour),
                TabState::Idle => (&bar.tab_idle_glyph, bar.tab_colour),
                TabState::Unread => (&bar.tab_unread_glyph, bar.tab_unread_colour),
            };
            let label = format!(
                "{glyph} {}",
                tab_label(&tab.label, look.footer.tab_label_width)
            );
            let (text, colour) = if tab.current {
                (format!("[{label}]"), bar.tab_current_colour)
            } else {
                (format!(" {label} "), colour)
            };
            (tab.session.as_str(), (text, Some(Color::Indexed(colour))))
        })
        .collect()
}

/// The label cut to `width` columns, ending in an ellipsis when it was cut.
fn tab_label(label: &str, width: usize) -> String {
    if visible_width(label) <= width {
        return label.to_owned();
    }
    let end = prefix_len(label, width.saturating_sub(visible_width(ELLIPSIS)));
    format!("{}{ELLIPSIS}", &label[..end])
}

/// The text of a row of the activities on its own: the spinner, its kind's label, the count and the
/// remote count when they show, then the elapsed time.
fn activity_text(activity: &FooterActivity, data: &FooterData, look: &Look) -> TextPiece {
    let (label, colour) = kind_look(activity.kind, look);
    let mut text = format!(
        "{} {label}",
        spinner_frame(&look.footer.spinner_frames, data.activity_frame)
    );
    if activity.count > 1 {
        let count = activity.count.to_string();
        text.push(' ');
        text.push_str(&fill(
            &look.footer.activity_count_format,
            &[("n", &count)],
        ));
    }
    if activity.remote > 0 {
        let remote = activity.remote.to_string();
        text.push(' ');
        text.push_str(&fill(
            &look.footer.activity_remote_format,
            &[("n", &remote)],
        ));
    }
    text.push(' ');
    text.push_str(&elapsed_text(activity.elapsed_secs, &look.footer));
    (text, Some(Color::Indexed(colour)))
}

/// The frame of `frames` the counter `tick` shows, `""` when there are none.
fn spinner_frame(frames: &[String], tick: usize) -> &str {
    if frames.is_empty() {
        ""
    } else {
        frames[tick % frames.len()].as_str()
    }
}

/// The git segment: the branch, then a count for each kind of change that is not zero.
pub(crate) fn git_spans(data: &FooterData, look: &Look) -> Vec<TextPiece> {
    let Some(git) = &data.git else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    if !git.branch.is_empty() {
        spans.push((
            git.branch.clone(),
            Some(Color::Indexed(look.theme.git_branch)),
        ));
    }
    for (count, colour, format) in [
        (
            git.staged,
            look.theme.git_staged,
            &look.theme.git_staged_format,
        ),
        (
            git.unstaged,
            look.theme.git_unstaged,
            &look.theme.git_unstaged_format,
        ),
        (
            git.untracked,
            look.theme.git_untracked,
            &look.theme.git_untracked_format,
        ),
    ] {
        if count > 0 {
            let text = fill(format, &[("count", &count.to_string())]);
            spans.push((text, Some(Color::Indexed(colour))));
        }
    }
    spans
}

/// The activity the slot shows: `activity_index` taken modulo the count of running activities.
/// `None` with none running.
pub fn shown_activity(
    activities: &[FooterActivity],
    activity_index: usize,
) -> Option<&FooterActivity> {
    activities.get(activity_index.checked_rem(activities.len())?)
}

/// The colour the activity slot draws its shown activity in, `None` with none running. The slot's
/// transition takes this colour.
pub fn activity_colour(data: &FooterData, look: &Look) -> Option<u8> {
    shown_activity(&data.activities, data.activity_index)
        .map(|activity| kind_look(activity.kind, look).1)
}

/// The activity segment: one fixed-width slot that shows one running activity as `{spinner} {label}`
/// then ` n/m`, its place among the running ones. The label is padded to the widest of the four kind
/// labels, not the running ones', so the slot keeps its width as it rotates and the segments after it
/// never move. `None` with none running. The spinner is FooterData::activity_frame, which its own timer advances;
/// its glyph takes `activity_spinner_colour` when set, else the kind's colour.
fn activity_slot(data: &FooterData, look: &Look) -> Option<Vec<TextPiece>> {
    const KINDS: [ActivityKind; 4] = [
        ActivityKind::Update,
        ActivityKind::Gate,
        ActivityKind::Build,
        ActivityKind::Jobs,
    ];
    let len = data.activities.len();
    let shown = data.activity_index.checked_rem(len)?;
    let activity = data.activities.get(shown)?;
    let spinner = spinner_frame(&look.footer.activity_spinner_frames, data.activity_frame);
    let width = KINDS
        .iter()
        .map(|&kind| visible_width(kind_look(kind, look).0))
        .fold(0, usize::max);
    let (label, colour) = kind_look(activity.kind, look);
    let pad = width.saturating_sub(visible_width(label));
    let glyph_colour = look.theme.footer.activity_spinner_colour.unwrap_or(colour);
    Some(vec![
        (spinner.to_owned(), Some(Color::Indexed(glyph_colour))),
        (
            format!(" {label}{} {}/{len}", " ".repeat(pad), shown + 1),
            Some(Color::Indexed(colour)),
        ),
    ])
}

/// The label and colour the footer draws one kind of background work in.
fn kind_look(kind: ActivityKind, look: &Look) -> (&str, u8) {
    let footer = &look.footer;
    let theme = &look.theme.footer;
    match kind {
        ActivityKind::Update => (
            footer.activity_update_label.as_str(),
            theme.activity_update_colour,
        ),
        ActivityKind::Gate => (
            footer.activity_gate_label.as_str(),
            theme.activity_gate_colour,
        ),
        ActivityKind::Build => (
            footer.activity_build_label.as_str(),
            theme.activity_build_colour,
        ),
        ActivityKind::Jobs => (
            footer.activity_jobs_label.as_str(),
            theme.activity_jobs_colour,
        ),
    }
}

/// The context figure's colour: the full colour from `context_full_percent` of the window up, the
/// warn colour from `context_warn_percent`, else the plain one. Integer maths, so the threshold is
/// exact.
fn context_colour(used: u64, limit: u64, look: &Look) -> u8 {
    let percent = u128::from(used) * 100;
    let at = |threshold: u8| percent >= u128::from(limit) * u128::from(threshold);
    let theme = &look.theme.footer;
    if limit > 0 && at(theme.context_full_percent) {
        theme.context_full_colour
    } else if limit > 0 && at(theme.context_warn_percent) {
        theme.context_warn_colour
    } else {
        theme.context_colour
    }
}

/// The percentage shown past the limit. It is the plan's cap, not a user mark.
const CONTEXT_CAP_PERCENT: &str = "100";

/// Whether the used tokens pass the window: the footer and the top bar both mark it with `context_over_mark`.
pub(super) fn context_over(counts: &ContextCounts) -> bool {
    counts.used > counts.limit
}

/// The bar, then used/limit as `ContextCounts` prints them, then the percentage and the over mark,
/// all in `contextFormat` (classic) or `contextRedesignFormat` (redesign). A `bar_width` of 0
/// leaves the bar and the space after it out. `None` without a positive limit.
fn context_text(counts: &ContextCounts, look: &Look, bar_width: usize) -> Option<String> {
    if counts.limit == 0 {
        return None;
    }
    let ratio = counts.used as f64 / counts.limit as f64;
    let filled = ((ratio * bar_width as f64).round() as usize).min(bar_width);
    let bar = format!(
        "{}{}",
        look.theme.footer.bar_filled.repeat(filled),
        look.theme.footer.bar_empty.repeat(bar_width - filled)
    );
    let (percent, over) = if context_over(counts) {
        (
            CONTEXT_CAP_PERCENT.to_owned(),
            look.footer.context_over_mark.as_str(),
        )
    } else {
        (
            format!("{:.*}", look.footer.context_percent_decimals, ratio * 100.0),
            "",
        )
    };
    let format = if look.redesign {
        &look.footer.context_redesign_format
    } else {
        &look.footer.context_format
    };
    let text = fill(
        format,
        &[
            ("bar", &bar),
            ("used", &counts.used_text),
            ("limit", &counts.limit_text),
            ("percent", &percent),
            ("over", over),
        ],
    );
    Some(if bar_width == 0 {
        text.trim_start().to_owned()
    } else {
        text
    })
}

/// The usage segment's reset prefix.
const USAGE_RESETS: &str = "\u{21bb}";

/// Cuts `spans` so the row fits `width` columns. A cut row ends in `ELLIPSIS`, styled like the
/// span it cut.
fn clip(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|span| visible_width(&span.content)).sum();
    if total <= width {
        return spans;
    }
    let keep = width.saturating_sub(visible_width(ELLIPSIS));
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for span in spans {
        let end = prefix_len(&span.content, keep - used);
        used += visible_width(&span.content[..end]);
        if end > 0 {
            out.push(Span::styled(span.content[..end].to_owned(), span.style));
        }
        if end < span.content.len() {
            let style = out.last().map_or_else(Style::default, |last| last.style);
            out.push(Span::styled(ELLIPSIS, style));
            return out;
        }
    }
    out
}

/// The longest prefix of `text` whose columns fit in `room`, as a byte length. It ends between
/// grapheme clusters, so a joined emoji is kept or dropped whole.
fn prefix_len(text: &str, room: usize) -> usize {
    let mut end = 0;
    let mut taken = 0;
    for cluster in text.graphemes(true) {
        let w = visible_width(cluster);
        if taken + w > room {
            break;
        }
        taken += w;
        end += cluster.len();
    }
    end
}

/// Cuts a name to `width` columns. It keeps the start of the text and ends in `ELLIPSIS`, styled
/// like the name.
fn clip_name(span: Span<'static>, width: usize) -> Span<'static> {
    let keep = width.saturating_sub(visible_width(ELLIPSIS));
    let end = prefix_len(&span.content, keep);
    Span::styled(format!("{}{ELLIPSIS}", &span.content[..end]), span.style)
}

/// One laid-out segment. Only the model is a `Name`; every other segment is a `Figure`.
enum Body {
    Name(Span<'static>),
    Figure(Vec<Span<'static>>),
}

struct Piece {
    segment: Segment,
    width: usize,
    body: Body,
}

impl Piece {
    fn new(segment: Segment, body: Body) -> Self {
        let width = match &body {
            Body::Name(span) => visible_width(&span.content),
            Body::Figure(spans) => spans.iter().map(|span| visible_width(&span.content)).sum(),
        };
        Self {
            segment,
            width,
            body,
        }
    }
}

/// Drops pieces from the end until the row fits `width`. The model gives up its tail first, so
/// the segment after it stays whole. A figure is cut only when it is the last piece left.
fn fit(mut pieces: Vec<Piece>, separator_width: usize, width: usize) -> Vec<Piece> {
    loop {
        let row = row_width(&pieces, separator_width);
        if row <= width {
            return pieces;
        }
        let overflow = row - width;
        let Some(tail) = pieces.pop() else {
            return pieces;
        };
        let Some(prev) = pieces.pop() else {
            return vec![clip_piece(tail, width)];
        };
        // The cut name keeps at least one column of text before its ellipsis.
        let name_survives = prev.width > overflow + visible_width(ELLIPSIS);
        if matches!(prev.body, Body::Name(_)) && name_survives {
            let target = prev.width - overflow;
            pieces.push(clip_piece(prev, target));
            pieces.push(tail);
            return pieces;
        }
        pieces.push(prev);
    }
}

fn row_width(pieces: &[Piece], separator_width: usize) -> usize {
    let text: usize = pieces.iter().map(|piece| piece.width).sum();
    text + separator_width * pieces.len().saturating_sub(1)
}

fn clip_piece(piece: Piece, width: usize) -> Piece {
    Piece::new(
        piece.segment,
        match piece.body {
            Body::Name(span) => Body::Name(clip_name(span, width)),
            Body::Figure(spans) => Body::Figure(clip(spans, width)),
        },
    )
}

