use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use frank_runtime::runtime::setup::Setup;
use frank_settings::chat::TabScope;
use frank_types::LaneState;
use frank_tui::fx::FxSurface;
use frank_tui::utils::{normalize_terminal_output, strip_terminal_sequences};
use frank_tui_chat::approval_row::drop_unbound;
use frank_tui_chat::chat::IssueShape;
use frank_tui_chat::chat::footer::{
    ChildFooter, DelegationView, LiveRow, LiveWork, PoolCounts, TabInfo, TabState, UsageReading,
    shown_activity,
};
use frank_tui_chat::chat::FooterLook;
use frank_panel_wire::{LaneInfo, SessionRowView};
use ratatui::text::Span;
use std::hash::{Hash, Hasher};

#[path = "footer_moved.rs"]
mod footer_moved;

use self::footer_moved::{
    changed_bars, footer_delegation, footer_usage, side_hint, tab_busy, token_fingerprint,
};
use super::retry::Retry;
use super::session::group_digits;
use super::*;

/// A session tab's label: its name when it has one, else its project directory, else the start of its id.
/// The daemon row carries no first message, so an unnamed session is told apart by its project directory.
fn tab_label(name: Option<&str>, project: &str, id: &str) -> String {
    name.filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            Path::new(project)
                .file_name()
                .map(|dir| dir.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| id.chars().take(8).collect())
}

/// What the footer and the busy row keep between frames: the footer as last built, the running
/// turn's live figures, and what this chat's lanes spent.
#[derive(Debug, Default)]
pub(super) struct FooterCache {
    built: Option<BuiltFooter>,
    live: LiveFigures,
    lanes: LaneSpend,
}

/// The footer as `footer` last built it, with the inputs it was built from. The busy flag, the
/// spinner and activity frames and the elapsed seconds are read live, so they are not in the key.
#[derive(Debug)]
struct BuiltFooter {
    /// The `footer_inputs` counter, the minute, the two floors and the token format fingerprint.
    key: (u64, i64, u64, u64, u64),
    data: FooterData,
}

/// Streamed characters taken as one token until the provider reports the reply's real count: the
/// shipped `charsPerToken` of `assets/config/app.toml`.
const LIVE_CHARS_PER_TOKEN: u64 = 4;

/// Most rate samples the busy row's graph draws, one cell each.
const LIVE_SAMPLES: usize = 16;

/// The least time one rate sample covers. A frame that comes sooner takes no sample.
const LIVE_SAMPLE_MS: u64 = 1000;

/// The running turn's output tokens and the newest reply's token rate, for the busy row. A streamed
/// delta only adds to `open_chars`; the frame that draws the row takes the samples.
#[derive(Debug, Default)]
struct LiveFigures {
    /// Output tokens of the turn's finished replies.
    settled: u64,
    /// Whether `settled` holds an estimate, for a reply that ended with no reported count.
    estimated: bool,
    /// What the turn's finished replies cost, in nano-USD. `None` until one reports a price.
    cost_nano: Option<i64>,
    /// Characters the newest reply streamed, zero once its count is in `settled`.
    open_chars: u64,
    /// The timing of the last finished call already seen, which tells a new one from it.
    seen: Option<frank_types::Timing>,
    /// When the last sample was taken, and `open_chars` then.
    sampled: Option<(Instant, u64)>,
    /// The newest reply's tokens per second, oldest first, at most `LIVE_SAMPLES`.
    rates: VecDeque<u64>,
}

impl LiveFigures {
    /// Figures for a turn that starts after the call `last`.
    fn start(last: Option<&Call>) -> Self {
        Self {
            seen: last.map(|call| call.timing),
            ..Self::default()
        }
    }

    /// Adds the cost and the reported count of the newest reply once its call finished, the count in
    /// place of the estimate of what streamed; a reply that arrived whole has no estimate.
    /// A compaction's call adds nothing.
    fn settle(&mut self, last: Option<&Call>) {
        let timing = last.map(|call| call.timing);
        if self.seen == timing {
            return;
        }
        self.seen = timing;
        let reply = last.filter(|call| call.purpose == frank_types::Purpose::Turn);
        if let Some(cost) = reply.and_then(|call| call.cost) {
            self.cost_nano = Some(self.cost_nano.unwrap_or(0).saturating_add(cost.0));
        }
        match reply.and_then(|call| call.usage.output) {
            Some(output) => {
                self.settled += output;
                self.open_chars = 0;
            }
            None => self.settle_estimate(),
        }
    }

    /// Keeps the estimate of a reply that has no reported count.
    fn settle_estimate(&mut self) {
        if self.open_chars > 0 {
            self.settled += self.open_chars.div_ceil(LIVE_CHARS_PER_TOKEN);
            self.estimated = true;
            self.open_chars = 0;
        }
    }

    /// Starts the newest reply at its first streamed content; the graph starts again with it.
    fn open_reply(&mut self, last: Option<&Call>) {
        self.settle(last);
        self.settle_estimate();
        self.rates.clear();
        self.sampled = Some((Instant::now(), 0));
    }

    /// Takes one rate sample when the last one is at least `LIVE_SAMPLE_MS` old.
    fn sample(&mut self) {
        let Some((at, chars)) = self.sampled.filter(|_| self.open_chars > 0) else {
            return;
        };
        let ms = at.elapsed().as_millis() as u64;
        if ms < LIVE_SAMPLE_MS {
            return;
        }
        if self.rates.len() == LIVE_SAMPLES {
            self.rates.pop_front();
        }
        let added = self.open_chars.saturating_sub(chars);
        self.rates
            .push_back(added * 1000 / (ms * LIVE_CHARS_PER_TOKEN));
        self.sampled = Some((Instant::now(), self.open_chars));
    }

    /// The turn's figures so far, with the rate samples while a reply is `streaming`. `None` before
    /// the first token.
    fn row(&self, streaming: bool) -> Option<LiveWork> {
        let tokens = self.settled + self.open_chars.div_ceil(LIVE_CHARS_PER_TOKEN);
        (tokens > 0).then(|| LiveWork::Reply {
            tokens: group_digits(tokens),
            estimated: self.estimated || self.open_chars > 0,
            rates: if streaming {
                self.rates.iter().copied().collect()
            } else {
                Vec::new()
            },
        })
    }
}

/// What this chat's lanes cost and how long the oldest has run, from the daemon's panel documents.
#[derive(Debug, Default)]
struct LaneSpend {
    /// Each lane's spend by lane id. A lane stays after it settles or leaves the document, so what
    /// it spent in the turn still counts.
    lanes: HashMap<String, LaneCost>,
    /// When the running turn began, in milliseconds since the Unix epoch.
    turn_ms: u64,
    /// When the oldest lane running in the last document was admitted, in the same milliseconds.
    oldest_ms: Option<u64>,
}

/// One lane's price in millionths of a US dollar: the latest, and as it stood when the turn began.
#[derive(Debug)]
struct LaneCost {
    now: u64,
    before: u64,
}

impl LaneSpend {
    /// Counts from here on for a turn that begins at `now_ms`.
    fn start_turn(&mut self, now_ms: u64) {
        self.turn_ms = now_ms;
        for cost in self.lanes.values_mut() {
            cost.before = cost.now;
        }
    }

    /// Takes one document's rows of this chat's lanes. A lane first seen here that was admitted
    /// before the turn began, such as one from before the chat opened, counts only what it spends
    /// from now on.
    fn read<'a>(&mut self, lanes: impl Iterator<Item = &'a LaneInfo>) {
        self.oldest_ms = None;
        // The daemon stamps an admission in whole seconds.
        let turn_secs = self.turn_ms / 1000;
        for lane in lanes {
            if lane.state == LaneState::Running
                && let Some(started) = lane.started_ms
            {
                self.oldest_ms = Some(self.oldest_ms.map_or(started, |oldest| oldest.min(started)));
            }
            // A lane with no price yet is held at zero, so its first price counts in full.
            let now = lane.cost_micros;
            match self.lanes.get_mut(&lane.id) {
                Some(cost) => cost.now = now.unwrap_or(cost.now),
                None => {
                    let now = now.unwrap_or(0);
                    let earlier = lane.started_ms.is_none_or(|ms| ms / 1000 < turn_secs);
                    let before = if earlier { now } else { 0 };
                    self.lanes.insert(lane.id.clone(), LaneCost { now, before });
                }
            }
        }
    }

    /// What the lanes spent since the turn began, in nano-USD.
    fn turn_nano(&self) -> i64 {
        let micros = self.lanes.values().fold(0u64, |sum, cost| {
            sum.saturating_add(cost.now.saturating_sub(cost.before))
        });
        i64::try_from(micros.saturating_mul(1000)).unwrap_or(i64::MAX)
    }
}

/// What `refresh_home` last read the feed, the running jobs, the session, the activity slot and
/// the footer look with, and the minute.
#[derive(Debug, PartialEq)]
pub(super) struct HomeKey {
    feed: usize,
    jobs: Option<(usize, u64)>,
    own: Option<String>,
    slot: u64,
    minute: i64,
    look: u64,
}

/// The footer look's home-row fingerprint: the token number formats and the cost fields `usd_text`
/// reads, so a look reload re-derives the rows when one of them changed.
pub fn home_look_fingerprint(look: &FooterLook) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (look.tokens_plain_below, look.tokens_kilo_decimal_below, look.tokens_kilo_whole_below, look.tokens_mega_decimal_below, look.tokens_decimal_places, &look.kilo_suffix, &look.mega_suffix, look.cost_small_below_cents, look.cost_small_decimals, look.cost_decimals, &look.cost_prefix).hash(&mut hasher);
    hasher.finish()
}

/// A side question (the `/issue` command) as the chat shows it. It is not a transcript row: the
/// question runs beside the reply and leaves neither the session nor the transcript changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwCard {
    /// The question the daemon is answering.
    pub question: String,
    /// The answer, or the failure that ended the question. `None` while it runs.
    pub answer: Option<String>,
    /// Whether the question is still running, which is when the interrupt key ends it.
    pub running: bool,
    /// Whether the card is an `/issue` card, drawn in the `panel.issueShape` placement, rather
    /// than a `/btw` card.
    pub issue: bool,
}

/// What the last reply that finished normally reported. The footer's context, cost and timing read it.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReplyStats {
    pub(super) total_tokens: Option<u64>,
    cost_nano: Option<i64>,
    ttft_ms: Option<u64>,
    prefill_tps: Option<f64>,
    decode_tps: Option<f64>,
    total_tps: Option<f64>,
}

/// The footer stats of a call that finished normally. `None` for an aborted or failed attempt,
/// which leaves the footer as it was. A window shorter than its floor is too short to time (the
/// provider's stamps are coarse there), so its rate is `None`; the decode rate then shows the
/// total rate in its place.
pub(super) fn reply_stats(
    call: &Call,
    prefill_floor_ms: u64,
    decode_floor_ms: u64,
) -> Option<ReplyStats> {
    if !frank_runtime::runtime::completed_reply(call) {
        return None;
    }
    let timing = &call.timing;
    let usage = &call.usage;
    let output = usage.output;
    let prompt = usage
        .input?
        .checked_add(usage.cache_read?)?
        .checked_add(usage.cache_write?);
    let total_tps = tokens_per_second(output, timing.total_ms());
    Some(ReplyStats {
        total_tokens: usage.total_tokens,
        cost_nano: call.cost.map(|cost| cost.0),
        ttft_ms: timing.ttft_ms(),
        prefill_tps: tokens_per_second(
            prompt,
            timing.ttft_ms().filter(|&ms| ms >= prefill_floor_ms),
        ),
        decode_tps: tokens_per_second(
            output,
            timing.decode_ms().filter(|&ms| ms >= decode_floor_ms),
        )
        .or(total_tps),
        total_tps,
    })
}

thread_local! {
    /// Set while `App::render` runs on this thread, so a blocking call on the paint path is counted.
    static IN_DRAW: Cell<bool> = const { Cell::new(false) };
}

/// Counts the blocking calls made on the draw path (`DRAW_PATH_IO`); a fresh count is read by
/// `draw_path_io`, which `FRANK_DRAW_IO=1` prints when the chat ends.
static DRAW_PATH_IO: AtomicU64 = AtomicU64::new(0);
/// Frames that entered `App::render`, so a zero I/O count is not an unpainted chat.
static DRAW_FRAMES: AtomicU64 = AtomicU64::new(0);
/// Frames whose drawn buffer equalled the previous frame's, so nothing visible changed.
static DRAW_UNCHANGED: AtomicU64 = AtomicU64::new(0);

/// Clears the draw marker when the frame ends.
pub struct DrawIoGuard;

impl Drop for DrawIoGuard {
    fn drop(&mut self) {
        IN_DRAW.with(|flag| flag.set(false));
    }
}

/// Marks the current thread as drawing until the guard drops.
pub fn enter_draw() -> DrawIoGuard {
    IN_DRAW.with(|flag| flag.set(true));
    DRAW_FRAMES.fetch_add(1, Ordering::Relaxed);
    DrawIoGuard
}

/// How many times the draw path was entered.
pub fn draw_frames() -> u64 {
    DRAW_FRAMES.load(Ordering::Relaxed)
}

/// Counts one frame whose drawn buffer equalled the previous frame's.
pub fn draw_unchanged() {
    DRAW_UNCHANGED.fetch_add(1, Ordering::Relaxed);
}

/// How many frames drew the same buffer as the frame before.
pub fn unchanged_draws() -> u64 {
    DRAW_UNCHANGED.load(Ordering::Relaxed)
}

/// Counts one blocking call, when it runs on the draw path.
pub fn note_draw_io() {
    if IN_DRAW.with(Cell::get) {
        DRAW_PATH_IO.fetch_add(1, Ordering::Relaxed);
    }
}

/// How many blocking calls ran on the draw path so far.
pub fn draw_path_io() -> u64 {
    DRAW_PATH_IO.load(Ordering::Relaxed)
}

/// What the footer-usage thread hands the chat: the usage reading, each window's key and percent,
/// and the delegation level. The draw path only applies this.
pub(crate) struct UsageRefresh {
    pub(crate) usage: Option<UsageReading>,
    pub(crate) keyed: Vec<(String, f64)>,
    pub(crate) delegation: Option<DelegationView>,
}

/// The footer's name for a thinking level. `off` has none.
pub fn thinking_label(level: ThinkingLevel) -> Option<&'static str> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal => Some("minimal"),
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High => Some("high"),
        ThinkingLevel::Xhigh => Some("xhigh"),
        ThinkingLevel::Max => Some("max"),
    }
}

/// The share of the context window `used` tokens fill, as a percent.
pub fn context_percent(used: u64, window: u64) -> f64 {
    used as f64 / window as f64 * 100.0
}

impl ChatState {
    /// Opens an `/issue` card for `question`, replacing one the chat was showing.
    pub fn start_issue(&mut self, question: &str) {
        self.btw = Some(BtwCard {
            question: question.trim().to_owned(),
            answer: None,
            running: true,
            issue: true,
        });
    }

    /// Opens the `/issue` drawer with no question when none is shown, so its draft row has a place.
    pub fn open_drawer(&mut self) {
        if self.btw.is_none() {
            self.btw = Some(BtwCard {
                question: String::new(),
                answer: None,
                running: false,
                issue: true,
            });
        }
    }

    /// Closes the side question's card. Esc does this, and so does a report that the question is
    /// over without one.
    pub fn close_btw(&mut self) {
        self.btw = None;
    }

    /// Writes an answered side question into the transcript as a local notice: the question on the
    /// first line, the answer after it, cleaned the way the card cleans them. The card then closes so
    /// the answer is not shown twice. Nothing goes to the session. `false` unless a question with an
    /// answer is open and has ended; an empty drawer card holds no question to write.
    pub fn open_btw_answer(&mut self) -> bool {
        let Some(card) = self.btw.as_ref() else {
            return false;
        };
        let Some(answer) = card.answer.as_ref() else {
            return false;
        };
        if card.running || card.question.is_empty() {
            return false;
        }
        let clean = |text: &str| strip_terminal_sequences(&normalize_terminal_output(text));
        let text = format!("{}\n{}", clean(&card.question), clean(answer));
        self.btw = None;
        self.push_notice(text);
        true
    }

    /// Whether a side question is still running: the state the interrupt key acts on.
    pub fn btw_running(&self) -> bool {
        self.btw.as_ref().is_some_and(|card| card.running)
    }

    /// Takes one piece of a side question's end: a streamed piece appends to the answer and the card
    /// keeps running; the final answer ends it. Its cost is added once per sid, even when its card
    /// has closed. A cancelled question closes its card, since the user's Esc is what asked for it. A piece for a card that has already ended is
    /// a replay (a refetch after the answer), so it changes nothing and adds no cost again.
    pub fn finish_btw(&mut self, outcome: &frank_rpc::protocol::BtwOutcome) {
        use frank_rpc::protocol::BtwOutcome;
        if let BtwOutcome::Answer {
            sid,
            cost_nano: Some(nano),
            ..
        } = outcome
            && self.side.costed_sids.insert(sid.clone())
        {
            self.side.cost_nano += nano;
        }
        let Some(card) = self.btw.as_mut() else {
            return;
        };
        if self.side.id.as_deref() != Some(outcome.sid()) || !card.running {
            return;
        }
        match outcome {
            BtwOutcome::Delta { text, .. } => {
                card.answer.get_or_insert_with(String::new).push_str(text);
            }
            BtwOutcome::Answer { text, .. } => {
                card.running = false;
                card.answer = Some(text.clone());
            }
            BtwOutcome::Failed { error, .. } => {
                card.running = false;
                card.answer = Some(error.clone());
            }
            BtwOutcome::Cancelled { .. } => self.btw = None,
        }
    }

    /// The side question's card: the question, the answer or the theme's waiting text, then the
    /// hint row. The hint is the interrupt key with the cancel text while the question runs, and
    /// with the close text when no turn runs, since Esc closes an answered card only then
    /// (`app.rs` Flow::Interrupt, `app/panel.rs`). An answered card beside a running turn has no
    /// hint row. The fold keeps the hint row and cuts the lines above it. `None` when no card is open.
    pub fn btw_card(&self, look: &PanelLook) -> Option<Vec<Line<'static>>> {
        let card = self.btw.as_ref()?;
        let dim = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
        let mut lines = Vec::new();
        if card.issue {
            lines.extend(
                self.side
                    .logs
                    .iter()
                    .map(|log| Line::styled(log.clone(), dim)),
            );
        }
        if !card.question.is_empty() {
            lines.push(Line::styled(card.question.clone(), dim));
            let body = match &card.answer {
                Some(answer) => answer.clone(),
                None => look.theme.panel_btw_card_waiting.clone(),
            };
            for row in body.lines() {
                lines.push(Line::raw(row.to_owned()));
            }
        }
        // An `/issue` drawer ends in its draft row and hint (`ISSUE_CARD_TAIL_ROWS` in frank-tui-chat's
        // panel.rs, which keeps them whole); a `/btw` card in its interrupt hint.
        let mut tail = Vec::new();
        if card.issue {
            let caret = if self.side.focus { "▌" } else { "" };
            tail.push(Line::raw(format!("> {}{caret}", self.side.draft.expanded())));
            let hint = side_hint(&self.side.sidechat_log_key, &self.interrupt_key);
            tail.push(Line::styled(hint, dim));
        } else {
            let hint = if card.running {
                Some(&look.theme.panel_btw_card_cancel)
            } else if self.busy_since.is_none() {
                Some(&look.theme.panel_btw_card_close)
            } else {
                None
            };
            // The whole line names the key, so an unbound interrupt leaves it out.
            if let Some(hint) = hint.filter(|_| !self.interrupt_key.is_empty()) {
                tail.push(Line::styled(
                    format!("{}: {}", self.interrupt_key, hint),
                    dim,
                ));
            }
        }
        let max = look
            .theme
            .panel_btw_card_max_rows
            .max(2)
            .max(tail.len() + 1);
        let body_rows = max - tail.len();
        if lines.len() > body_rows {
            let hidden = lines.len() - (body_rows - 1);
            lines.truncate(body_rows - 1);
            lines.push(Line::raw(
                look.theme
                    .panel_btw_card_more
                    .replace("{count}", &hidden.to_string()),
            ));
        }
        lines.extend(tail);
        Some(lines)
    }

    /// The sidechat strip: one row naming the `/issue` drawer's state. `None` unless
    /// `panel.sidechatStrip` is on and the drawer is in the `drawer` placement. The strip is `kept`
    /// once the drawer is collapsed with a logged line. The hint names the focus key the keymap
    /// binds, and the sid shows once a side question has one.
    pub fn side_strip(&self, look: &PanelLook, limits: &PanelLimits) -> Option<Line<'static>> {
        if !limits.sidechat_strip || limits.issue_shape != IssueShape::Drawer {
            return None;
        }
        let dim = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
        let state = if !self.side.focus && !self.side.logs.is_empty() {
            format!(
                "kept · {} logged · {}",
                self.side.logs.len(),
                self.side.sidechat_focus_key
            )
        } else {
            let sid = self
                .side
                .id
                .as_ref()
                .map_or_else(String::new, |id| format!(" · {id}"));
            let cost = format!("${:.2}", self.side.cost_nano as f64 / 1_000_000_000.0);
            format!(
                "idle{sid} · {} · {cost} · /issue or {}",
                self.model, self.side.sidechat_focus_key
            )
        };
        Some(Line::from(vec![
            Span::styled(format!("{} ", limits.sidechat_glyph), dim),
            Span::styled(
                "sidechat",
                Style::default().fg(Color::Indexed(look.theme.panel_title)),
            ),
            Span::styled(format!(" ─ {state}"), dim),
        ]))
    }

    /// Advances the root's hub cursor and returns how many envelopes arrived. Root mail is drawn
    /// only as pointer rows, so this draws nothing; it keeps the `/reply` target current. The view
    /// only peeks, so the root's own `hub wait` still receives every message.
    pub fn poll_hub(&mut self, hub: &Hub) -> usize {
        self.hub.poll(hub)
    }

    /// Reads what this chat's own lanes cost for the busy row, and with `draw` (`chat.agentMessages`)
    /// draws the messages they sent each other since the last document. `session` is this chat's
    /// session and `root` the hub's root name, whose mail has pointer rows of its own.
    pub fn poll_agent_messages(
        &mut self,
        session: Option<&str>,
        root: &str,
        feed: &PanelState,
        draw: bool,
    ) {
        let notes = self
            .agent_traffic
            .poll(session, root, &self.rosters.subagents, feed);
        let traffic = &self.agent_traffic;
        let own = feed
            .lanes
            .iter()
            .flatten()
            .filter(|lane| traffic.owns(&lane.id));
        self.footer_cache
            .get_mut()
            .get_or_insert_default()
            .lanes
            .read(own);
        if !draw {
            return;
        }
        match &mut self.held_notes {
            Some(held) => held.extend(notes),
            None => self.push_agent_notes(notes),
        }
    }

    /// Keeps messages between agents off the transcript until `release_agent_messages`: a `!` run
    /// writes its output into the transcript's last row, so no other row may land under it.
    pub fn hold_agent_messages(&mut self) {
        self.held_notes = Some(Vec::new());
    }

    /// Draws the messages held since `hold_agent_messages`.
    pub fn release_agent_messages(&mut self) {
        let held = self.held_notes.take().unwrap_or_default();
        self.push_agent_notes(held);
    }

    /// Adds `notes` below the newest settled row, above the text a reply is streaming, so the reply
    /// keeps its one row. They join the entry already there when it holds messages between agents.
    fn push_agent_notes(&mut self, notes: Vec<AgentNote>) {
        if notes.is_empty() {
            return;
        }
        // Messages between agents are harness messages: they open a turn, or join the open one.
        self.turn_owner.harness();
        let at = self
            .entries
            .iter()
            .rposition(|entry| {
                !matches!(
                    entry,
                    Entry::Assistant { streaming: true, .. } | Entry::Thinking { streaming: true, .. }
                )
            })
            .map_or(0, |settled| settled + 1);
        if at > 0
            && let Entry::AgentNotes(run) = &mut self.entries[at - 1]
        {
            run.extend(notes);
            self.touch_row(at - 1);
            return;
        }
        let fold = self.turn_owner.next_fold();
        self.entries
            .insert_fold(at, Entry::AgentNotes(notes), fold);
    }

    /// The agent that last messaged the root, the target of `/reply`.
    pub fn last_from(&self) -> Option<&str> {
        self.hub.last_from()
    }

    /// The texts the chat draws from the theme.
    pub fn texts(&self) -> &chat_theme::Look {
        &self.texts
    }

    /// Points the footer at the model and level the chat now runs. The context limit is the window
    /// the footer's context segment divides the reply's tokens by. Only a reasoning row shows its
    /// level, and `off` shows none.
    pub fn set_model(
        &mut self,
        provider: &str,
        id: &str,
        ctx_limit: Option<u64>,
        reasoning: bool,
        level: ThinkingLevel,
    ) {
        let before = self.model.clone();
        self.show_model(provider, id);
        if self.model != before {
            self.timing_stale = true;
        }
        let thinking = reasoning.then_some(level);
        if self.ctx_limit != ctx_limit || self.thinking != thinking {
            self.ctx_limit = ctx_limit;
            self.thinking = thinking;
            self.footer_inputs += 1;
        }
    }

    /// The plan-mode flag the footer's plan segment draws, mirrored from the chat's own flag.
    pub fn set_plan(&mut self, on: bool) {
        if self.plan != on {
            self.plan = on;
            self.footer_inputs += 1;
        }
    }

    /// Sets the footer's goal status text; `None` clears it.
    pub fn set_goal_label(&mut self, label: Option<String>) {
        if self.goal_label != label {
            self.goal_label = label;
            self.footer_inputs += 1;
        }
    }

    /// Sets the footer's daemon link text; `None` clears it.
    pub fn set_daemon_label(&mut self, label: Option<String>) {
        if self.daemon_label != label {
            self.daemon_label = label;
            self.footer_inputs += 1;
        }
    }

    /// Sets the footer's daemon activity: the running sessions. `None` hides the segment.
    pub fn set_daemon_activity(&mut self, sessions: Option<usize>) {
        if self.daemon_activity != sessions {
            self.daemon_activity = sessions;
            self.footer_inputs += 1;
        }
    }

    /// Sets the footer's delegation segment; `None` draws nothing.
    pub fn set_delegation(&mut self, delegation: Option<DelegationView>) {
        if self.delegation != delegation {
            self.delegation = delegation;
            self.footer_inputs += 1;
        }
    }

    /// Marks the session orchestrated, or not: the orchestrate segment reads `on` or `off`.
    pub fn set_orchestrated(&mut self, orchestrated: bool) {
        if self.orchestrated != orchestrated {
            self.orchestrated = orchestrated;
            self.footer_inputs += 1;
        }
    }

    /// Sets the pool counts the pool segment draws; `None` draws nothing.
    pub fn set_pool(&mut self, pool: Option<PoolCounts>) {
        if self.pool != pool {
            self.pool = pool;
            self.footer_inputs += 1;
        }
    }

    /// Sets the session name the footer's session segment draws; `None` draws nothing.
    pub fn set_session(&mut self, name: Option<String>) {
        if self.session != name {
            self.session = name;
            self.footer_inputs += 1;
            self.set_current_tab_state();
        }
    }

    /// Sets the running lane count the footer's lanes segment draws; `0` draws nothing.
    pub fn set_lanes(&mut self, lanes: usize) {
        if self.lanes != lanes {
            self.lanes = lanes;
            self.footer_inputs += 1;
        }
    }

    /// The state the chat itself knows for its own session: asking (an ask or a held approval),
    /// running, or `None` when neither.
    fn local_tab_state(&self) -> Option<TabState> {
        if self.ask.is_some() || self.approval.is_some() || !self.approvals.is_empty() {
            Some(TabState::Ask)
        } else if self.busy_since.is_some() {
            Some(TabState::Running)
        } else {
            None
        }
    }

    /// The chat's own tab, drawn when the feed's rows leave its session out: the session name the
    /// chat shows, else the project-directory rule, and the state the chat knows.
    fn current_tab(&self, current: &str, project: &str) -> TabInfo {
        TabInfo {
            session: current.to_owned(),
            label: tab_label(self.session.as_deref(), project, current),
            state: self.local_tab_state().unwrap_or(TabState::Idle),
            current: true,
        }
    }

    /// Refreshes the chat's own tab's state from what the chat knows at once (asking, running or
    /// idle), without waiting for the feed's rows. Other tabs, and the tab's label, are not touched.
    pub fn set_current_tab_state(&mut self) {
        let state = self.local_tab_state().unwrap_or(TabState::Idle);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.current) else {
            return;
        };
        if tab.state != state {
            tab.state = state;
            self.footer_inputs += 1;
        }
    }

    /// Rebuilds the session tabs from the daemon's session rows, the feed's `sessions`. `project` is the
    /// chat's working directory and `current` the session it shows. Scope `Project` keeps only the
    /// project's rows; scope `All` lists the project's rows first, then the rest by last activity.
    /// A row is kept while it runs, asks or is unread, and the current session is always kept. The
    /// list is capped at `count`, the current tab included. A session busy at the last read and not
    /// busy now becomes unread, unless it is the current one at this read or was at the last. The
    /// chat's own tab is drawn from the chat's state, and is added when the rows leave it out.
    pub fn set_tab_rows(
        &mut self,
        rows: Vec<SessionRowView>,
        project: &str,
        current: &str,
        scope: TabScope,
        count: usize,
    ) {
        let listed: HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        let busy: HashSet<&str> = rows
            .iter()
            .filter(|row| tab_busy(row.state))
            .map(|row| row.id.as_str())
            .collect();
        let finished: Vec<String> = self
            .tabs_busy
            .iter()
            .filter(|id| {
                let id = id.as_str();
                listed.contains(id)
                    && !busy.contains(id)
                    && id != current
                    && id != self.tabs_current
            })
            .cloned()
            .collect();
        self.tabs_unread.extend(finished);
        self.tabs_unread.remove(current);
        self.tabs_unread.retain(|id| listed.contains(id.as_str()));
        self.tabs_busy = busy.iter().map(|id| (*id).to_owned()).collect();

        let unread = &self.tabs_unread;
        let mut kept: Vec<&SessionRowView> = rows
            .iter()
            .filter(|row| {
                let is_current = row.id == current;
                let in_scope = scope == TabScope::All || is_current || row.project == project;
                in_scope
                    && (is_current || busy.contains(row.id.as_str()) || unread.contains(&row.id))
            })
            .collect();
        kept.sort_by_key(|row| (row.project != project, Reverse(row.last_event_ms)));
        let pinned = kept.iter().copied().find(|row| row.id == current);
        kept.truncate(count);
        if let Some(row) =
            pinned.filter(|row| count > 0 && !kept.iter().any(|shown| shown.id == row.id))
        {
            kept.truncate(count.saturating_sub(1));
            kept.push(row);
        }
        let mut tabs: Vec<TabInfo> = kept
            .into_iter()
            .map(|row| {
                let state = match row.state {
                    SessionPhase::WaitingOnAsk | SessionPhase::AwaitingApproval => TabState::Ask,
                    phase if tab_busy(phase) => TabState::Running,
                    _ if unread.contains(&row.id) => TabState::Unread,
                    _ => TabState::Idle,
                };
                // The chat's own session is drawn from what the chat knows, not from the feed's row.
                // `set_current_tab_state` below applies that once the tabs are stored.
                TabInfo {
                    session: row.id.clone(),
                    label: tab_label(row.name.as_deref(), &row.project, &row.id),
                    state,
                    current: row.id == current,
                }
            })
            .collect();
        // The feed may not list the chat's own session yet; its tab stays, the cap still holds.
        if count > 0 && !current.is_empty() && !listed.contains(current) {
            tabs.truncate(count - 1);
            tabs.insert(0, self.current_tab(current, project));
        }
        if self.tabs != tabs {
            self.tabs = tabs;
            self.footer_inputs += 1;
        }
        self.tabs_current = current.to_owned();
        self.set_current_tab_state();
    }

    /// Applies the footer's usage and delegation, read every `chat.usageRefreshSecs` (`every`). Called
    /// once per frame on the draw path, so it never reads the metrics index or the settings itself:
    /// the index and the settings load run on a `footer-usage` thread, which hands back a
    /// `UsageRefresh`. A reading lands only when that thread finishes, and the next one starts after
    /// `every` from it. A bar whose percent moved since the previous reading plays the `topbarUsage`
    /// surface.
    pub fn refresh_usage(&mut self, every: Duration) {
        if let Some(job) = &self.usage_job {
            match job.try_recv() {
                Ok(refresh) => {
                    self.usage_job = None;
                    self.apply_usage(refresh);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.usage_job = None,
            }
        }
        if self.usage_read_at.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("footer-usage".into())
            .spawn(move || {
                note_draw_io();
                let setup = Setup::load(None).ok();
                let (usage, keyed) = match setup.as_ref().and_then(footer_usage) {
                    Some((reading, keyed)) => (Some(reading), keyed),
                    None => (None, Vec::new()),
                };
                // The delegation level is read with the usage from the same loaded setup, so a settings edit shows within one usage interval.
                let delegation = setup.as_ref().and_then(footer_delegation);
                let _ = tx.send(UsageRefresh {
                    usage,
                    keyed,
                    delegation,
                });
            });
        if spawned.is_ok() {
            self.usage_job = Some(rx);
        }
    }

    fn apply_usage(&mut self, refresh: UsageRefresh) {
        // One live effect per surface, so only the first changed bar plays.
        if let Some(&index) = changed_bars(&self.usage_keyed, &refresh.keyed).first() {
            self.sidebar.fx_trigger(FxSurface::TopbarUsage, Some(index));
        }
        if self.usage != refresh.usage {
            self.footer_inputs += 1;
        }
        self.usage = refresh.usage;
        self.usage_keyed = refresh.keyed;
        self.usage_read_at = Some(Instant::now());
        self.set_delegation(refresh.delegation);
    }

    /// Sets the footer's background activities, one per kind, empty when none runs.
    pub fn set_activities(&mut self, activities: Vec<FooterActivity>) {
        if self.activities != activities {
            self.activities = activities;
            self.footer_inputs += 1;
        }
        self.set_activity_index(self.activity_index);
    }

    /// Sets which running activity the activity slot shows, taken modulo the count. When the shown
    /// kind changes, the slot's transition starts, so the new kind fades in on its own colour.
    pub fn set_activity_index(&mut self, index: usize) {
        if self.activity_index != index {
            self.activity_index = index;
            self.footer_inputs += 1;
        }
        let shown = shown_activity(&self.activities, index).map(|activity| activity.kind);
        if shown != self.activity_slot_kind {
            self.activity_slot_kind = shown;
            if shown.is_some() {
                self.sidebar.fx_trigger(FxSurface::FooterActivity, None);
            }
        }
    }

    /// Whether the activity segment has anything to draw: the idle loop ticks the spinner only
    /// while it does.
    pub fn has_activities(&self) -> bool {
        !self.activities.is_empty() || self.lanes > 0
    }

    /// Sets the profile name the footer's profile segment draws.
    pub fn set_profile(&mut self, name: String) {
        if self.profile.as_deref() != Some(name.as_str()) {
            self.profile = Some(name);
            self.footer_inputs += 1;
        }
    }

    /// Sets the footer's `/loop` status text; `None` clears it.
    pub fn set_loop_label(&mut self, label: Option<String>) {
        if self.loop_label != label {
            self.loop_label = label;
            self.footer_inputs += 1;
        }
    }

    /// Whether `refresh_home` must read the feed again. It must unless the feed pointer, the running
    /// jobs, the session, the activity slot, the minute and the footer look fingerprint all match
    /// the last read. Each call records the key it was given, so a false answer keeps the key it
    /// matched.
    pub fn home_refresh_due(&mut self, feed: usize, jobs: Option<(usize, u64)>, own: Option<&str>, slot: u64, look: u64) -> bool {
        let key = HomeKey { feed, jobs, own: own.map(str::to_owned), slot, minute: chrono::Local::now().timestamp() / 60, look };
        if self.home_key.as_ref() == Some(&key) {
            return false;
        }
        self.home_key = Some(key);
        true
    }

    /// Opens `/plan-review` over `plan`: the last reply at the moment it opened.
    pub fn open_plan_review(&mut self, plan: Option<String>) {
        let mut review = PlanReview::new();
        review.open();
        self.overlay = Overlay::PlanReview(review);
        self.plan_text = plan;
    }

    /// Closes `/plan-review` and forgets the text it showed.
    pub fn close_plan_review(&mut self) {
        self.overlay = Overlay::Closed;
        self.plan_text = None;
    }

    /// The text `/plan-review` draws its rows from.
    pub fn plan_text(&self) -> Option<&str> {
        self.plan_text.as_deref()
    }

    /// The open plan review, which answers the keys.
    pub fn plan_review(&mut self) -> Option<&mut PlanReview> {
        match &mut self.overlay {
            Overlay::PlanReview(review) => Some(review),
            _ => None,
        }
    }

    /// Takes the open plan review out of the state for one frame: the painter holds it mutably
    /// while the chat screen borrows the rest of the state.
    pub fn take_plan_review(&mut self) -> Option<PlanReview> {
        match std::mem::replace(&mut self.overlay, Overlay::Closed) {
            Overlay::PlanReview(review) => Some(review),
            other => {
                self.overlay = other;
                None
            }
        }
    }

    /// Puts back a review `take_plan_review` took. A review that closed itself is dropped.
    pub fn restore_plan_review(&mut self, review: PlanReview) {
        if review.is_open() {
            self.overlay = Overlay::PlanReview(review);
        }
    }

    /// Writes the footer's provider/id. The only writer of that string.
    pub(super) fn show_model(&mut self, provider: &str, id: &str) {
        let model = format!("{provider}/{id}");
        if self.model != model {
            self.model = model;
            self.footer_inputs += 1;
        }
    }

    /// Starts a turn: the chat is busy and the turn counts.
    pub fn start_turn(&mut self) {
        self.turn += 1;
        self.mark_busy();
    }

    /// Marks the chat busy with the compacting phase: a compaction's summary is being made.
    pub fn mark_busy_compacting(&mut self) {
        self.set_compacting(true);
        self.mark_busy();
    }

    /// Marks the chat busy with the reattaching phase: the chat is dialing the daemon again.
    pub fn mark_busy_reattaching(&mut self) {
        self.reattaching = true;
        self.mark_busy();
    }

    /// Sets the compacting phase. Its start plays the `Compacting` surface on the status row, which
    /// loops until the phase ends; setting the phase it already has leaves the effect as it is.
    pub(super) fn set_compacting(&mut self, on: bool) {
        if self.compacting == on {
            return;
        }
        self.compacting = on;
        if on {
            self.sidebar.fx_trigger(FxSurface::Compacting, None);
        } else {
            self.sidebar.fx_stop(FxSurface::Compacting);
        }
    }

    /// Marks the chat busy without counting a turn. A manual compaction runs this way.
    pub fn mark_busy(&mut self) {
        self.busy_since = Some(Instant::now());
        let cache = self.footer_cache.get_mut().get_or_insert_default();
        cache.live = LiveFigures::start(self.last_reply.as_ref());
        cache.lanes.start_turn(frank_types::now_ms());
        self.first_content = None;
        self.streamed_chars = 0;
        self.text_streaming = false;
        self.tools_running = 0;
        self.set_current_tab_state();
    }

    /// Marks the next turn as one another client began on this session, so its prompt is drawn
    /// when it arrives.
    pub fn follow_foreign_turn(&mut self) {
        self.follows_foreign_turn = true;
    }

    pub fn end_turn(&mut self) {
        self.end_turn_as(false);
    }

    /// Ends the drawing of a turn. `kept` says the daemon still runs the turn after a cut (`Rejoin::running`): its
    /// calls in flight keep their cards, since their events come on the rejoined connection. A kept turn's calls are
    /// marked cut, since the cut may have lost deltas of their arguments.
    pub fn end_turn_as(&mut self, kept: bool) {
        self.flush_stream();
        if kept {
            for call in &mut self.streamed {
                call.cut = true;
            }
        } else {
            self.settle_streamed();
        }
        self.busy_since = None;
        self.set_compacting(false);
        self.reattaching = false;
        self.text_streaming = false;
        self.tools_running = 0;
        self.follows_foreign_turn = false;
        self.clear_retry_status();
        self.set_current_tab_state();
    }

    /// What the status row says the turn is doing: waiting out a retry, running or writing a tool
    /// call, writing the reply's text, or otherwise waiting on the model.
    pub fn busy_phase(&self) -> BusyPhase {
        if self.reattaching {
            BusyPhase::Reattaching
        } else if matches!(self.retry, Retry::Waiting(_)) {
            BusyPhase::Retry
        } else if self.compacting {
            BusyPhase::Compacting
        } else if self.tools_running > 0
            || self.streamed.iter().any(|call| !call.claimed && !call.cut)
        {
            BusyPhase::Tool
        } else if self.text_streaming {
            BusyPhase::Replying
        } else {
            BusyPhase::Thinking
        }
    }

    /// The interrupt hint the status row draws after the seconds, with the interrupt key filled in. Empty while
    /// reattaching.
    pub fn busy_hint(&self) -> String {
        if self.reattaching {
            return String::new();
        }
        let key = key_text(&self.interrupt_key);
        let keys = [("key", key.as_str())];
        fill_template(&drop_unbound(&self.texts.busy_hint, &keys), &keys)
    }

    /// The busy row's text after the first press of the interrupt key, naming the bound key.
    pub fn cancel_confirm_hint(&self) -> String {
        format!("{} again to stop", format_key_text(&self.interrupt_key, true))
    }

    /// The busy row's live figures: the count, the rate and its samples while a reply streams, the
    /// count alone between replies, and the running children while a call waits on them, each with the
    /// turn's cost and the oldest running lane's time. `None` while reattaching.
    pub fn live_row(&self) -> Option<LiveRow> {
        if self.reattaching {
            return None;
        }
        let mut cache = self.footer_cache.borrow_mut();
        let FooterCache { live, lanes, .. } = cache.get_or_insert_default();
        live.settle(self.last_reply.as_ref());
        let work = self.lane_wait().or_else(|| {
            live.sample();
            live.row(self.first_content.is_some())
        });
        let cost = live
            .cost_nano
            .unwrap_or(0)
            .saturating_add(lanes.turn_nano());
        Some(LiveRow {
            work,
            cost_nano: (cost != 0).then_some(cost),
            oldest_lane_secs: lanes
                .oldest_ms
                .map(|started| frank_types::now_ms().saturating_sub(started) / 1000),
        })
    }

    /// The running children of this chat while a `task` or `hub` call runs beside them. The tokens are
    /// the daemon's lane counts, which the child roster carries.
    fn lane_wait(&self) -> Option<LiveWork> {
        use frank_tools_lanes::tools::{hub, task};
        let waits = self.streamed.iter().any(|call| {
            call.claimed && (call.name == task::NAME.as_str() || call.name == hub::NAME.as_str())
        });
        if !waits {
            return None;
        }
        let mut running = 0usize;
        let mut tokens = 0u64;
        for child in &self.rosters.subagents {
            if child.status == ChildStatus::Running {
                running += 1;
                tokens = tokens.saturating_add(child.tokens.unwrap_or(0));
            }
        }
        (running > 0).then(|| LiveWork::Lanes {
            running,
            tokens: (tokens > 0).then(|| group_digits(tokens)),
        })
    }

    /// Counts `chars` streamed characters into the live figures. `opens` says they are a reply's first.
    pub(super) fn count_live(&mut self, chars: u64, opens: bool) {
        let live = &mut self.footer_cache.get_mut().get_or_insert_default().live;
        if opens {
            live.open_reply(self.last_reply.as_ref());
        }
        live.open_chars += chars;
    }

    /// Moves the footer spinner one frame. The turn loop calls it on each tick while busy.
    pub fn advance_spinner(&mut self) {
        self.spinner_frame = self.spinner_frame.wrapping_add(1);
    }

    /// Moves the activity slot's spinner one frame. Each loop's activity timer calls it (clock::activity_timer), so the slot animates at footer.activityIntervalMs in a reply, a bash job, a build and an idle chat alike.
    pub fn advance_activity_spinner(&mut self) {
        self.activity_frame = self.activity_frame.wrapping_add(1);
    }

    /// The footer spinner's frame counter, read by the turn loop's visible-change key.
    pub fn spinner_frame(&self) -> usize {
        self.spinner_frame
    }

    /// The activity slot's frame counter, read by the visible-change key.
    pub fn activity_frame(&self) -> usize {
        self.activity_frame
    }

    pub fn busy_elapsed(&self) -> Option<Duration> {
        self.busy_since.map(|since| since.elapsed())
    }

    /// Whether the interrupt key would stop a reply or another cancellable run, which takes two presses while
    /// `chat.cancelConfirmMs` is above 0. An idle chat, a running side question and a reattach take one.
    pub fn stops_reply(&self) -> bool {
        self.busy_elapsed().is_some()
            && self.busy_phase() != BusyPhase::Reattaching
            && !self.btw_running()
    }

    /// What the footer shows now. A running turn shows its spinner, live elapsed time, model,
    /// and the last reply's context and cost. An idle footer shows the model, context and cost,
    /// with no spinner or timing. `tokens` prints the context counts. The two floors are the
    /// shortest windows, in milliseconds, whose rates the footer shows.
    /// The footer for one frame. The cached footer serves while nothing it was built from changed:
    /// `footer_inputs`, the minute, the two floors and the token format. The busy flag, the frames and
    /// the elapsed seconds are read live on every call.
    pub fn footer(
        &self,
        tokens: &TokenFormat<'_>,
        prefill_floor_ms: u64,
        decode_floor_ms: u64,
    ) -> FooterData {
        let now = chrono::Local::now();
        let key = (
            self.footer_inputs,
            now.timestamp() / 60,
            prefill_floor_ms,
            decode_floor_ms,
            token_fingerprint(tokens),
        );
        let mut cache = self.footer_cache.borrow_mut();
        let FooterCache { built, live, .. } = cache.get_or_insert_default();
        let mut data = match built.as_ref() {
            Some(cached) if cached.key == key => cached.data.clone(),
            _ => {
                let data = self.build_footer(tokens, prefill_floor_ms, decode_floor_ms, &now);
                *built = Some(BuiltFooter {
                    key,
                    data: data.clone(),
                });
                data
            }
        };
        // The redesign's busy row draws this rate while a reply streams, so it is the live one then.
        if self.redesign
            && self.first_content.is_some()
            && let Some(&rate) = live.rates.back()
        {
            data.decode_tps = Some(rate as f64);
        }
        data.busy = self.busy_since.is_some();
        data.spinner_frame = self.spinner_frame;
        data.activity_frame = self.activity_frame;
        data.elapsed_secs = self.busy_elapsed().map(|elapsed| elapsed.as_secs());
        data.session_tokens = self.session_line(tokens);
        data
    }

    fn build_footer(
        &self,
        tokens: &TokenFormat<'_>,
        prefill_floor_ms: u64,
        decode_floor_ms: u64,
        now: &chrono::DateTime<chrono::Local>,
    ) -> FooterData {
        let busy = self.busy_since.is_some();
        let last = self
            .last_reply
            .as_ref()
            .and_then(|call| reply_stats(call, prefill_floor_ms, decode_floor_ms));
        let ctx = self.footer_context(tokens);
        FooterData {
            busy,
            spinner_frame: self.spinner_frame,
            activity_frame: self.activity_frame,
            elapsed_secs: self.busy_elapsed().map(|elapsed| elapsed.as_secs()),
            model: self.model.clone(),
            reasoning: self.thinking.and_then(thinking_label).map(str::to_owned),
            ctx,
            cost_nano: last.and_then(|reply| reply.cost_nano),
            ttft_ms: last
                .filter(|_| !self.timing_stale)
                .and_then(|reply| reply.ttft_ms),
            prefill_tps: last
                .filter(|_| !self.timing_stale)
                .and_then(|reply| reply.prefill_tps),
            decode_tps: last
                .filter(|_| !self.timing_stale)
                .and_then(|reply| reply.decode_tps),
            total_tps: last
                .filter(|_| !self.timing_stale)
                .and_then(|reply| reply.total_tps),
            git: None,
            plan: self.plan,
            loop_label: self.loop_label.clone(),
            goal_label: self.goal_label.clone(),
            daemon_label: self.daemon_label.clone(),
            daemon_activity: self.daemon_activity,
            delegation: self.delegation.clone(),
            orchestrated: self.orchestrated,
            pool: self.pool.clone(),
            tabs: self.tabs.clone(),
            session: self.session.clone(),
            usage: self.usage.clone(),
            lanes: self.lanes,
            clock: Some(now.format("%H:%M").to_string()),
            activities: self.activities.clone(),
            activity_index: self.activity_index,
            profile: self.profile.clone(),
            child: self.read_only_mark().map(|mark| ChildFooter {
                label: mark.label.clone(),
                lane: mark.lane.clone(),
                seat: mark.seat.clone(),
                parent: mark.parent.clone(),
                back_key: String::new(),
            }),
            vim_label: None,
            session_tokens: None, // Read live in `footer()` on every call, like the busy flag and the frames.
        }
    }
}
