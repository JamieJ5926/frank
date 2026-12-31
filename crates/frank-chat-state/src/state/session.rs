use super::stream::{card_key, streamed_card, streamed_draw};
use super::transcript::{
    DecisionFloor, compaction_note, fixed_context_note, push_custom_rows, rules_card, time_label,
};
use super::*;
use crate::tree_rows::earlier_notice;
use frank_rpc::window::round_at_ms;
use frank_runtime::panel::Rosters;
use frank_types::{CustomMessage, LaneLive, LiveBlock, RunningCall, UserMessageContent};

/// The tool result messages among `messages`, the ones a later page's pending cards search.
fn tool_results(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .filter(|message| matches!(message, Message::ToolResult(_)))
        .cloned()
        .collect()
}

/// A session file's byte length and modified time: what says the file gained a message.
pub(super) type Stamp = (u64, SystemTime);

/// What a read-only view draws of one session file: its rows and their folds, the file's stamp, its
/// session id and its newest compaction.
type ReadOnlyRows = (Vec<Entry>, Vec<TurnFold>, Option<Stamp>, Option<String>, Option<String>);

/// What the footer marks while a child is open: the child's label, the lane and seat it runs as,
/// and the parent it hangs under, `root` for the chat itself.
#[derive(Debug, Clone)]
pub struct ChildMark {
    pub label: String,
    pub lane: Option<String>,
    pub seat: Option<String>,
    pub parent: String,
}

/// A child lane's transcript, drawn in place of the chat's own. The chat's rows stay live behind
/// it, so a reply that runs while a child is open still lands in the parent's transcript.
#[derive(Debug)]
pub(super) struct ReadOnly {
    path: PathBuf,
    /// The child's session id, from its header: the parent of the child's own children. `None` for a
    /// session file the disk does not hold, whose rows come from the archive, which keeps no id.
    session: Option<String>,
    /// What the footer marks while this child is open.
    mark: ChildMark,
    /// The child's rows, rebuilt from its session file whenever that file grows.
    rows: Vec<Entry>,
    /// The revs of `rows`, from the chat's rev counter, parallel to it.
    row_revs: Vec<u64>,
    /// The turn fold of each of `rows`, parallel to it.
    folds: Vec<TurnFold>,
    /// The stamp the rows were built from.
    stamp: Option<Stamp>,
    /// The id of the newest compaction on the child's branch when its rows were built, so a
    /// compaction the file gained is seen when the rows are rebuilt.
    compaction: Option<String>,
    /// The parent's scroll view as it stood when the child opened, with its anchor, so the parent
    /// comes back to the same text though its rows changed meanwhile.
    parent_scroll: ScrollView,
    /// The places `/back` returns to in the parent, set aside while the child has its own.
    parent_return: Vec<ScrollView>,
}

/// The reply the open child is streaming, revealed at the main chat's pace.
#[derive(Debug, Default)]
pub(super) struct LiveReply {
    /// The paced reveal; `None` shows text as it arrives.
    reveal: Option<StreamBuffer>,
    /// The message's blocks taken so far, shown or still in the reveal.
    received: Vec<LiveBlock>,
    /// The message number of `received`.
    message: u64,
    phase: LivePhase,
}

/// Where the open child's streamed reply stands.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum LivePhase {
    /// No live row. The rows are the session file's, plus the last reply drawn as finished while
    /// the file does not hold it yet.
    #[default]
    Idle,
    /// A child just opened and what its lane streams is not known yet. Text it had already
    /// streamed is shown at once, as a transcript is.
    Joining,
    /// The message is in progress.
    Streaming,
    /// The message ended and the reveal still holds text.
    Ended,
}

/// The part of a block that grows: its text, or a tool call's argument JSON.
fn block_body(block: &LiveBlock) -> &str {
    match block {
        LiveBlock::Thinking { text } | LiveBlock::Text { text } => text,
        LiveBlock::Tool { args, .. } => args,
    }
}

fn block_body_mut(block: &mut LiveBlock) -> &mut String {
    match block {
        LiveBlock::Thinking { text } | LiveBlock::Text { text } => text,
        LiveBlock::Tool { args, .. } => args,
    }
}

/// Whether `older` is `newer` as it stood earlier: the same block, holding no more of it.
fn block_prefix(older: &LiveBlock, newer: &LiveBlock) -> bool {
    let same = match (older, newer) {
        (LiveBlock::Thinking { .. }, LiveBlock::Thinking { .. })
        | (LiveBlock::Text { .. }, LiveBlock::Text { .. }) => true,
        (
            LiveBlock::Tool { id, name, .. },
            LiveBlock::Tool {
                id: new_id,
                name: new_name,
                ..
            },
        ) => id == new_id && name == new_name,
        _ => false,
    };
    same && block_body(newer).starts_with(block_body(older))
}

/// The length and modified time of `path`, which say whether a session file gained a message.
pub(super) fn file_stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// What a compaction entry records, as the transcript row needs it. `at_ms` is the entry's time in
/// milliseconds, which is also the timestamp of the summary message the replay reads.
#[derive(Debug, Clone)]
pub(super) struct CompactionFact {
    pub(super) at_ms: u64,
    pub(super) before: u64,
    pub(super) after: Option<u64>,
}

impl CompactionFact {
    pub(super) fn new(timestamp: &str, before: u64, after: Option<u64>) -> Self {
        let at_ms = DateTime::parse_from_rfc3339(timestamp)
            .ok()
            .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
            .unwrap_or(0);
        Self {
            at_ms,
            before,
            after,
        }
    }
}

/// `at` on the clock of `zone`, written by the strftime `pattern`. A pattern chrono cannot read
/// gives the RFC 3339 time, because a theme's typo must not take the chat down.
pub fn stamp(zone: TimestampZone, at: DateTime<Utc>, pattern: &str) -> String {
    let items: Vec<Item<'_>> = StrftimeItems::new(pattern).collect();
    if items.iter().any(|item| matches!(item, Item::Error)) {
        return at.to_rfc3339();
    }
    match zone {
        TimestampZone::Local => at
            .with_timezone(&chrono::Local)
            .format_with_items(items.iter())
            .to_string(),
        TimestampZone::Utc => at.format_with_items(items.iter()).to_string(),
    }
}

/// `n` with a comma before each group of three digits, as pi's `toLocaleString` writes it.
pub fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

impl ChatState {
    /// Empties the transcript, the queues and the open overlay for a new session, and pins
    /// the scroll view to the end. It restarts the session counters: the turn, the start time and the
    /// last event. The model, the level, the timestamp zone and the expanded flags stay: they describe
    /// the chat, not the session. The draft stays in the box: one parked for a picker or a `/tree` prompt
    /// comes back, and the query or prompt ends. A move to another session calls `stash_draft` after it.
    pub fn reset(&mut self) {
        self.drop_stream();
        self.reply_whole = false;
        self.streamed.clear();
        self.drop_load();
        self.clear_rows();
        self.turn_sums = TurnSums::default();
        self.turn_owner = TurnOwner::default();
        self.page_results.clear();
        self.drawn_start = 0;
        self.decisions_from_floor = false;
        self.tail_clipped = false;
        self.readonly = None;
        self.catchup_return.clear();
        self.compaction_seen = None;
        self.reset_live(LivePhase::Idle);
        self.footer_inputs += 1;
        self.status_text = None;
        self.steering.clear();
        self.queued_rows.clear();
        self.steer_ids.clear();
        self.landed.clear();
        self.follow_up.clear();
        if self.input.parked.is_some() {
            self.input.unpark();
        } else if matches!(self.overlay, Overlay::Settings(_)) {
            // Nothing is parked under `/settings` yet: the box holds its filter.
            self.input.take();
        }
        self.overlay = Overlay::Closed;
        self.plan_text = None;
        self.orchestrated = false;
        self.tree_move = None;
        self.last_reply = None;
        self.measured_context = None;
        self.last_end = None;
        self.last_finished_reply = None;
        self.reply_from = self.entries.len();
        self.reply_open = false;
        self.text_streaming = false;
        self.tools_running = 0;
        self.first_content = None;
        self.busy_since = None;
        self.turn = 0;
        self.started_at_ms = frank_types::now_ms();
        self.last_event = None;
        self.rosters = Rosters::default();
        self.report_session = None;
        self.sidebar.clear_fx();
        self.sidebar.clear_inbox_seen();
        self.scroll.go_bottom();
        self.selection = None;
        self.set_current_tab_state();
    }

    /// Puts the draft in the input history, where Up finds it, and empties the box. The chat calls it
    /// when another session is shown, so one session's text is never sent to another. A blank box
    /// adds nothing.
    pub fn stash_draft(&mut self) {
        self.input.remember(self.input_history_limit);
        self.input.take();
    }

    /// `/cls`: empties the drawn transcript without touching the session, the way jcode's
    /// view-only clear keeps the model's context. A lane view it was showing closes, so the
    /// cleared transcript is the one on screen. The next turn appends below the empty view.
    pub fn clear_view(&mut self) {
        self.drop_load();
        self.readonly = None;
        self.catchup_return.clear();
        self.reset_live(LivePhase::Idle);
        self.clear_rows();
        self.drop_run();
        self.page_results.clear();
        self.drawn_start = 0;
        self.decisions_from_floor = false;
        self.tail_clipped = false;
        self.history_moved = false;
        self.reply_from = self.entries.len();
        self.footer_inputs += 1;
        self.selection = None;
        self.scroll.go_bottom();
    }

    /// The lane whose session the chat shows read-only, when one is open.
    pub fn read_only_path(&self) -> Option<&Path> {
        self.readonly.as_ref().map(|state| state.path.as_path())
    }

    /// The session id of the child the chat shows read-only, when one is open.
    pub fn read_only_session(&self) -> Option<&str> {
        self.readonly.as_ref().and_then(|state| state.session.as_deref())
    }

    /// The rows the transcript draws: the open child's, else this chat's own.
    pub fn drawn_entries(&self) -> &[Entry] {
        match &self.readonly {
            Some(state) => &state.rows,
            None => &self.entries,
        }
    }

    /// The turn fold of each row `drawn_entries` gives, parallel to it.
    pub fn turn_folds(&self) -> &[TurnFold] {
        match &self.readonly {
            Some(state) => &state.folds,
            None => self.entries.turn_folds(),
        }
    }

    /// The revs of the rows `drawn_entries` gives, parallel to it.
    pub fn entry_revs(&self) -> &[u64] {
        match &self.readonly {
            Some(state) => &state.row_revs,
            None => self.entries.revs(),
        }
    }

    /// What the footer marks while a child is open, `None` when the chat shows its own transcript.
    pub fn read_only_mark(&self) -> Option<&ChildMark> {
        self.readonly.as_ref().map(|state| &state.mark)
    }

    /// Shows `path`'s session in place of this chat's transcript, as `/resume` draws a session.
    /// The chat's own rows keep taking events behind it, so nothing said while the child is open
    /// is lost when it closes.
    pub fn open_read_only(&mut self, path: PathBuf, mark: ChildMark) -> anyhow::Result<()> {
        let (rows, folds, stamp, session, compaction) = self.read_session(&path)?;
        self.show_read_only(path, mark, (rows, folds, stamp, Some(session), compaction));
        Ok(())
    }

    /// The chat's rows for the archive's messages of a session file, as the chat draws them: a `user`
    /// row is a user message, an `assistant` row a finished reply, a `custom:<type>` row a custom
    /// message drawn as the replay draws it, and any other row a notice of its text. `texts` is the
    /// chat's theme texts, so the rows read as the file view reads them.
    pub fn archive_entries(
        zone: TimestampZone,
        texts: &chat_theme::Look,
        rows: &[frank_archive::session_archive::SessionRow],
    ) -> Vec<Entry> {
        let time = |millis: i64| time_label(zone, u64::try_from(millis).unwrap_or_default());
        let mut drawn = Rows::default();
        // The archive draws no turn folds and no usage footer, so the turn and the sums a custom
        // row moves are never read back here.
        let mut turn = TurnOwner::default();
        let mut sums = TurnSums::default();
        for row in rows {
            if let Some(custom_type) = row.role.strip_prefix("custom:") {
                let custom = CustomMessage {
                    custom_type: custom_type.to_owned(),
                    content: UserMessageContent::Text(row.text.clone()),
                    display: true,
                    details: None,
                    timestamp: u64::try_from(row.timestamp_ms).unwrap_or_default(),
                };
                push_custom_rows(&mut drawn, &mut turn, &mut sums, zone, texts, &custom);
                continue;
            }
            drawn.push(match row.role.as_str() {
                "user" => Entry::User {
                    text: row.text.clone(),
                    time: time(row.timestamp_ms),
                    images: Vec::new(),
                    harness: false,
                },
                "assistant" => Entry::Assistant {
                    text: row.text.clone(),
                    streaming: false,
                    time: Some(time(row.timestamp_ms)),
                    interrupted: false,
                },
                _ => Entry::Notice(row.text.clone()),
            });
        }
        rules_card::number_stops(&mut drawn);
        drawn.into_vec()
    }

    /// Shows the archive's `rows` for `path`, a session file the disk does not hold, in place of this
    /// chat's transcript, as `open_read_only` shows a file. The view has no stamp, so the file is read
    /// once it appears. `rows` come from `archive_entries`.
    pub fn open_archived_read_only(&mut self, path: PathBuf, mark: ChildMark, rows: Vec<Entry>) {
        let folds = vec![TurnFold::Plain; rows.len()];
        self.show_read_only(path, mark, (rows, folds, None, None, None));
    }

    /// Makes the read-only view show `path` with `shown`, in place of any child view open.
    fn show_read_only(&mut self, path: PathBuf, mark: ChildMark, shown: ReadOnlyRows) {
        let (rows, folds, stamp, session, compaction) = shown;
        let row_revs = self.alloc_revs(rows.len());
        self.footer_inputs += 1;
        match &mut self.readonly {
            Some(state) => {
                // Another child, or this one compacted since: the places saved in the rows that
                // were open go with them.
                if state.path != path || state.compaction != compaction {
                    self.catchup_return.clear();
                }
                state.path = path;
                state.session = session;
                state.rows = rows;
                state.row_revs = row_revs;
                state.folds = folds;
                state.stamp = stamp;
                state.compaction = compaction;
                state.mark = mark;
            }
            None => {
                self.readonly = Some(ReadOnly {
                    path,
                    session,
                    rows,
                    row_revs,
                    folds,
                    stamp,
                    compaction,
                    mark,
                    parent_scroll: self.scroll.clone(),
                    parent_return: std::mem::take(&mut self.catchup_return),
                });
            }
        }
        self.reset_live(LivePhase::Joining);
        self.scroll.go_bottom();
    }

    /// Rebuilds the open child's rows when its session file has grown, so a running lane reads
    /// live. Returns whether the rows changed.
    pub fn refresh_read_only(&mut self) -> bool {
        matches!(self.reread_child(), Ok(true))
    }

    /// Replaces the open child's rows with its session file's when the file's stamp changed, and
    /// says whether it did. An error is a changed file that could not be read.
    fn reread_child(&mut self) -> anyhow::Result<bool> {
        let Some(state) = &self.readonly else {
            return Ok(false);
        };
        let stamp = file_stamp(&state.path);
        if stamp.is_none() || stamp == state.stamp {
            return Ok(false);
        }
        let (rows, folds, stamp, session, compaction) = self.read_session(&state.path)?;
        let compacted = compaction != state.compaction;
        let row_revs = self.alloc_revs(rows.len());
        let follow = self.scroll.is_following();
        let offset = self.scroll.offset();
        if let Some(state) = self.readonly.as_mut() {
            state.session = Some(session);
            state.rows = rows;
            state.row_revs = row_revs;
            state.folds = folds;
            state.stamp = stamp;
            state.compaction = compaction;
        }
        // The places saved in the child view point into the rows it had before the compaction.
        if compacted {
            self.catchup_return.clear();
        }
        if follow {
            self.scroll.go_bottom();
        } else {
            self.scroll.set_offset(offset);
        }
        Ok(true)
    }

    /// Reveals the open child's streamed reply through `buffer` at its paced rate from now on.
    pub fn pace_live(&mut self, buffer: StreamBuffer) {
        self.live.reveal = Some(buffer);
    }

    /// Moves the open child's streamed reply one frame, and returns whether another frame is
    /// owed. `live` is what the lane is producing: the blocks of its message in progress, none
    /// when no message is, and its running calls; `None` when that is not known yet.
    /// The reply is the trailing live rows: thinking, text and tool cards in stream order. Once
    /// the message ends and its text is all shown, the session file's rows replace them in one
    /// step. A file that has not landed yet leaves the rows drawn as finished until it does.
    /// Does nothing when no child is open.
    pub fn follow_live(&mut self, live: Option<&LaneLive>) -> bool {
        if self.readonly.is_none() {
            return false;
        }
        let known = live.is_some();
        let message = live.filter(|live| !live.blocks.is_empty());
        match self.live.phase {
            LivePhase::Idle | LivePhase::Joining => {
                self.refresh_read_only();
                if let Some(live) = message
                    && !self.child_holds(&live.blocks)
                {
                    self.live.message = live.message;
                    self.take_live(&live.blocks);
                    self.live.phase = LivePhase::Streaming;
                } else if known {
                    self.live.phase = LivePhase::Idle;
                }
            }
            // The file is not re-read from here on: its growth is this very message.
            LivePhase::Streaming => {
                let received = &self.live.received;
                match message.filter(|live| live.message == self.live.message) {
                    Some(live)
                        if live.blocks.len() >= received.len()
                            && received
                                .iter()
                                .zip(&live.blocks)
                                .all(|(old, new)| block_prefix(old, new)) =>
                    {
                        self.take_live(&live.blocks);
                    }
                    // An older snapshot.
                    Some(live)
                        if live.blocks.len() <= received.len()
                            && live
                                .blocks
                                .iter()
                                .zip(received)
                                .all(|(old, new)| block_prefix(old, new)) => {}
                    // The message ended. A new one waits: its snapshots hold all its blocks.
                    _ => self.live.phase = LivePhase::Ended,
                }
            }
            LivePhase::Ended => {}
        }
        if matches!(self.live.phase, LivePhase::Streaming | LivePhase::Ended)
            && let Some(reveal) = self.live.reveal.as_mut()
        {
            let ops = reveal.flush_smooth_frame();
            self.append_live_ops(ops);
        }
        let holds = self
            .live
            .reveal
            .as_ref()
            .is_some_and(|reveal| !reveal.is_empty());
        if self.live.phase == LivePhase::Ended && !holds {
            // The writer thread may not have put the message in the file yet. `Idle` reads the
            // file again once its stamp moves.
            let reread = self.refresh_read_only();
            if !reread {
                self.settle_live_row();
            }
            self.reset_live(LivePhase::Idle);
            self.start_running(live);
            return message.is_some() || !reread;
        }
        if self.live.phase == LivePhase::Idle {
            self.start_running(live);
        }
        holds || self.live.phase == LivePhase::Ended
    }

    /// Forgets the streamed reply taken so far, with the text the reveal still holds.
    fn reset_live(&mut self, phase: LivePhase) {
        self.live.received.clear();
        if let Some(reveal) = self.live.reveal.as_mut() {
            reveal.clear();
        }
        self.live.phase = phase;
    }

    /// Whether the open child's newest rows already hold every block, so the snapshot is of a
    /// message its session file has. Blank text and thinking draw no file row and are skipped.
    fn child_holds(&self, blocks: &[LiveBlock]) -> bool {
        let Some(state) = &self.readonly else {
            return false;
        };
        let mut rows = state.rows.iter().rev();
        blocks.iter().rev().all(|block| match block {
            LiveBlock::Thinking { text: block } => {
                block.trim().is_empty()
                    || rows
                        .find_map(|row| match row {
                            Entry::Thinking { text, .. } => Some(text),
                            _ => None,
                        })
                        .is_some_and(|held| held.starts_with(block.trim_end()))
            }
            LiveBlock::Text { text: block } => {
                block.trim().is_empty()
                    || rows
                        .find_map(|row| match row {
                            Entry::Assistant { text, .. } => Some(text),
                            _ => None,
                        })
                        .is_some_and(|held| held.starts_with(block.trim_end()))
            }
            LiveBlock::Tool { id, name, .. } => rows
                .find_map(|row| match row {
                    Entry::Tool(card) => Some(card),
                    _ => None,
                })
                .is_some_and(|card| match id.is_empty() {
                    true => name.is_empty() || card.name == *name,
                    false => card.id == *id,
                }),
        })
    }

    /// Takes what `blocks` holds beyond `received`, whose blocks are prefixes of them.
    fn take_live(&mut self, blocks: &[LiveBlock]) {
        for (index, block) in blocks.iter().enumerate() {
            let new = index >= self.live.received.len();
            let seen = if new {
                self.live.received.push(block.clone());
                0
            } else {
                let held = block_body_mut(&mut self.live.received[index]);
                let seen = held.len();
                if seen == block_body(block).len() {
                    continue;
                }
                held.push_str(&block_body(block)[seen..]);
                seen
            };
            match block {
                LiveBlock::Thinking { text } => self.feed_live(&text[seen..], true),
                LiveBlock::Text { text } => self.feed_live(&text[seen..], false),
                LiveBlock::Tool { id, name, args } => {
                    // The card lands after the text before it.
                    if let Some(reveal) = self.live.reveal.as_mut() {
                        let ops = reveal.flush();
                        self.append_live_ops(ops);
                    }
                    self.draw_live_tool(card_key(id, index), name, args, new);
                }
            }
        }
    }

    /// Takes new text or thinking of the streamed reply: through the reveal, or at once while
    /// joining or without one.
    fn feed_live(&mut self, delta: &str, thinking: bool) {
        if delta.is_empty() {
            return;
        }
        match self.live.reveal.as_mut() {
            Some(reveal) if self.live.phase != LivePhase::Joining => {
                let ops = if thinking {
                    reveal.push_reasoning(delta)
                } else {
                    reveal.push_text(delta)
                };
                self.append_live_ops(ops);
            }
            _ => self.append_live(delta, thinking),
        }
    }

    /// Shows what the reveal gave.
    fn append_live_ops(&mut self, ops: Vec<StreamOp>) {
        for op in ops {
            match op {
                StreamOp::Text(delta) => self.append_live(&delta, false),
                StreamOp::Reasoning(delta) => self.append_live(&delta, true),
            }
        }
    }

    /// Extends the open child's last row when it is a live row of this kind, else settles the live
    /// row and starts one, with a fresh rev.
    fn append_live(&mut self, delta: &str, thinking: bool) {
        let Some(state) = self.readonly.as_mut() else {
            return;
        };
        match state.rows.last_mut() {
            Some(Entry::Thinking {
                text,
                streaming: true,
                ..
            }) if thinking => text.push_str(delta),
            Some(Entry::Assistant {
                text,
                streaming: true,
                ..
            }) if !thinking => text.push_str(delta),
            _ => {
                self.settle_live_row();
                let row = if thinking {
                    Entry::Thinking {
                        text: delta.to_owned(),
                        streaming: true,
                        seconds: None,
                        cut: false,
                        tokens: None,
                    }
                } else {
                    Entry::Assistant {
                        text: delta.to_owned(),
                        streaming: true,
                        time: Some(clock_hms(self.zone)),
                        interrupted: false,
                    }
                };
                self.push_live_row(row);
                return;
            }
        }
        if let Some(last) = state.row_revs.last_mut() {
            *last = Rows::alloc_rev();
        }
        if self.scroll.is_following() {
            self.scroll.go_bottom();
        }
    }

    fn push_live_row(&mut self, row: Entry) {
        let Some(state) = self.readonly.as_mut() else {
            return;
        };
        state.rows.push(row);
        state.row_revs.push(Rows::alloc_rev());
        state.folds.push(TurnFold::Plain);
        if self.scroll.is_following() {
            self.scroll.go_bottom();
        }
    }

    /// Draws a live tool block on its one pending card, as the chat's own streamed card is drawn.
    /// A call that named no tool has no card until its arguments show one.
    fn draw_live_tool(&mut self, key: String, name: &str, args: &str, new: bool) {
        let (note, preview) = streamed_draw(name, args, &self.texts);
        let Some(state) = self.readonly.as_mut() else {
            return;
        };
        let drawn = (!new)
            .then(|| {
                state.rows.iter().rposition(|row| {
                    matches!(row, Entry::Tool(card) if card.id == key && card.status == ToolStatus::Pending)
                })
            })
            .flatten();
        if let Some(at) = drawn {
            if let Entry::Tool(card) = &mut state.rows[at] {
                card.note = note;
                if let Some((_, body)) = preview {
                    card.body = body;
                }
                state.row_revs[at] = Rows::alloc_rev();
            }
            if self.scroll.is_following() {
                self.scroll.go_bottom();
            }
            return;
        }
        let (name, body) = match preview {
            Some((tool, body)) if name.is_empty() => (tool, body),
            Some((_, body)) => (name, body),
            None if name.is_empty() => return,
            None => (name, CardBody::Text(String::new())),
        };
        self.settle_live_row();
        self.push_live_row(Entry::Tool(streamed_card(key, name.to_owned(), note, body)));
    }

    /// Marks the open child's live rows finished, each with a fresh rev.
    fn settle_live_row(&mut self) {
        let Some(state) = self.readonly.as_mut() else {
            return;
        };
        let mut settled = false;
        for (row, rev) in state.rows.iter_mut().zip(&mut state.row_revs) {
            match row {
                Entry::Assistant { streaming, .. } | Entry::Thinking { streaming, .. }
                    if *streaming =>
                {
                    *streaming = false;
                    *rev = Rows::alloc_rev();
                    settled = true;
                }
                _ => {}
            }
        }
        if settled && self.scroll.is_following() {
            self.scroll.go_bottom();
        }
    }

    /// Starts the clock of each pending card whose call the lane is running, so its header counts
    /// from when the call started.
    fn start_running(&mut self, live: Option<&LaneLive>) {
        let (Some(state), Some(live)) = (self.readonly.as_mut(), live) else {
            return;
        };
        if live.running.is_empty() {
            return;
        }
        let (now, now_ms) = (Instant::now(), frank_types::now_ms());
        for (row, rev) in state.rows.iter_mut().zip(&mut state.row_revs) {
            if let Entry::Tool(card) = row
                && card.status == ToolStatus::Pending
                && card.started.is_none()
                && let Some(RunningCall { since_ms, .. }) =
                    live.running.iter().find(|call| call.id == card.id)
                && let Some(started) =
                    now.checked_sub(Duration::from_millis(now_ms.saturating_sub(*since_ms)))
            {
                card.started = Some(started);
                *rev = Rows::alloc_rev();
            }
        }
    }

    /// Puts this chat's own transcript back, at the place the scroll held when the child opened.
    pub fn close_read_only(&mut self) -> bool {
        let Some(state) = self.readonly.take() else {
            return false;
        };
        self.reset_live(LivePhase::Idle);
        self.footer_inputs += 1;
        self.scroll = state.parent_scroll;
        self.catchup_return = state.parent_return;
        true
    }

    /// Puts `entry` at `row` of the open child's transcript, under a rev of its own.
    pub(super) fn put_child_row(&mut self, row: usize, entry: Entry) {
        if let Some(state) = self.readonly.as_mut() {
            state.rows[row] = entry;
            state.row_revs[row] = Rows::alloc_rev();
        }
    }

    /// A session file's messages as the chat draws them, with the file's stamp, its id, and the id of
    /// the newest compaction on its branch.
    pub(super) fn read_session(
        &self,
        path: &Path,
    ) -> anyhow::Result<(Vec<Entry>, Vec<TurnFold>, Option<Stamp>, String, Option<String>)> {
        // Stamped before the read, so an append during it leaves an old stamp and is read next time.
        let stamp = file_stamp(path);
        let session = SessionManager::open_read_only(path)?;
        let floor = session.branch_message_floor_ms();
        let context = session.build_session_context(None)?;
        let compaction = session
            .entries_of_kinds(true, |kind| {
                matches!(kind, frank_session::session::store::Kind::Compaction)
            })?
            .last()
            .and_then(|entry| match entry.as_ref() {
                SessionEntry::Compaction(compaction) => Some(compaction.id.clone()),
                _ => None,
            });
        // The context starts at the newest compaction, which may sit inside a round.
        let round = session.round_open_at(round_at_ms(&context.messages))?;
        let rows = self.replay_rows(&context.messages, &[], DecisionFloor::Full(floor), round);
        let folds = rows.turn_folds().to_vec();
        Ok((
            rows.into_vec(),
            folds,
            stamp,
            session.header().id.clone(),
            compaction,
        ))
    }

    /// Replaces the transcript with a session's context, drawn as `apply` draws it live, and pins the
    /// scroll view to the end. A tool result settles the card of its call; a call with no result stays
    /// pending. The footer seeds its stats from `last_call`, the last call that ended on a reply.
    /// `earlier` is the count of messages before `messages` the daemon did not send; a notice row
    /// leads the transcript while it is above zero, and the drawn transcript starts there. The
    /// fixed-context note in force is drawn last, so every rebuild keeps it.
    /// `decision_floor` is the earliest message timestamp on the active branch before compaction,
    /// when known locally; the archive window falls back to `messages`' own first timestamp.
    /// Aborts the older page in flight: its indexes belong to the transcript it was fetched for.
    pub fn drop_load(&mut self) {
        if let Some(job) = self.load_job.take() {
            job.abort();
        }
    }

    /// `replace_history_with_floor` for a caller whose `messages` start at the session's first one:
    /// no compaction hides a lower bound, and no round is open before them.
    pub fn replace_history(
        &mut self,
        messages: &[Message],
        last_call: Option<&Call>,
        earlier: usize,
    ) {
        self.replace_history_with_floor(messages, last_call, earlier, None, false);
    }

    /// `replace_history` with the original branch lower bound for the Decisions card's archive
    /// window, when the chat can read that bound from its local session file.
    /// `round` is whether a round is open before `messages`' first reply: the mirror window's flag.
    pub fn replace_history_with_floor(
        &mut self,
        messages: &[Message],
        last_call: Option<&Call>,
        earlier: usize,
        decision_floor: Option<i64>,
        round: bool,
    ) {
        self.drop_stream();
        self.drop_load();
        if let Some(child) = self.readonly.take() {
            self.catchup_return = child.parent_return;
        }
        self.reset_live(LivePhase::Idle);
        self.footer_inputs += 1;
        self.decisions_from_floor = decision_floor.is_some();
        let rows = self.replay_rows(messages, &[], DecisionFloor::Full(decision_floor), round);
        self.turn_owner = rows.open_turn;
        self.round = rows.open_round;
        self.entries = rows;
        self.page_results = if earlier > 0 {
            tool_results(messages)
        } else {
            Vec::new()
        };
        self.drawn_start = earlier;
        self.history_moved = false;
        if earlier > 0 {
            self.insert_row(0, Entry::Notice(earlier_notice(earlier)));
        }
        self.push_fixed_note();
        self.last_reply = last_call
            .filter(|call| frank_runtime::runtime::completed_reply(call))
            .cloned();
        self.last_end = seeded_end(messages);
        // The newest reply here already stands in the rows above, so its `MessageEnd` after a
        // reload must not draw it again. The seed carries the reply's own fingerprint, so a
        // distinct reply sharing its millisecond still draws.
        self.last_finished_reply = messages.iter().rev().find_map(|message| match message {
            Message::Assistant(reply) => Some((reply.timestamp, ReplyFingerprint::of(reply))),
            _ => None,
        });
        self.reply_from = self.entries.len();
        self.timing_stale = false;
        self.footer_inputs += 1;
        self.scroll.go_bottom();
        self.selection = None;
        self.tail_clipped = false;
    }

    /// Sets how many loaded entries the transcript keeps, from `chat.transcriptKeepRows`. The next
    /// `replace_history` caps to it; zero keeps every entry.
    pub fn set_loaded_keep(&mut self, keep: usize) {
        self.loaded_keep = keep;
    }

    /// Drops the newest loaded entries beyond `keep` (zero keeps all). The drop is from the tail, so
    /// the page just put at the front stays, and `drawn_start` stays a message index. The next time
    /// the view sits at the bottom, the caller reloads the daemon's recent window.
    pub fn cap_loaded(&mut self, keep: usize) {
        if keep == 0 || self.entries.len() <= keep {
            return;
        }
        self.entries.truncate(keep);
        self.reply_from = self.reply_from.min(self.entries.len());
        self.run_from = self.run_from.min(self.entries.len());
        self.tail_clipped = true;
    }

    /// Whether a cap dropped rows below the loaded page. Cleared by the caller that reloads them.
    pub fn tail_clipped(&self) -> bool {
        self.tail_clipped
    }

    pub fn clear_tail_clipped(&mut self) {
        self.tail_clipped = false;
    }

    /// The message index the drawn transcript starts at, which the next older page ends before.
    pub fn drawn_from(&self) -> usize {
        self.drawn_start
    }

    /// True once after the daemon's history moved under the drawn rows, which clears the flag: the
    /// caller redraws the transcript from the daemon's history.
    pub fn take_history_moved(&mut self) -> bool {
        std::mem::take(&mut self.history_moved)
    }

    /// Puts an older page of the transcript above the rows drawn. While the drawn transcript starts
    /// above zero its leading row is the notice for the messages not loaded, and the page's rows
    /// replace it. `earlier` is what is still not loaded above the page, which gets a notice of its
    /// own. `newer` is the loaded messages after the page, the search set for its pending cards. The
    /// view keeps the rows it showed.
    /// `round` is whether a round is open before the page's first reply: the page window's flag.
    pub fn prepend_history(
        &mut self,
        messages: &[Message],
        newer: &[Message],
        earlier: usize,
        keep: usize,
        round: bool,
    ) {
        let before = self.entries.len();
        if self.drawn_start > 0 {
            self.remove_row(0);
        }
        let search: Vec<Message> = newer.iter().chain(&self.page_results).cloned().collect();
        let decisions = if self.decisions_from_floor {
            DecisionFloor::Skip
        } else {
            DecisionFloor::Full(None)
        };
        let rows = self.replay_rows(messages, &search, decisions, round);
        // Nothing pages further back once the top is loaded, so the search set is kept only while
        // an older page can still follow.
        if earlier > 0 {
            self.page_results.extend(tool_results(messages));
        } else {
            self.page_results.clear();
        }
        self.entries.splice_front_rows(rows);
        transcript::rules_card::number_stops(&mut self.entries);
        self.drawn_start = earlier;
        if earlier > 0 {
            self.insert_row(0, Entry::Notice(earlier_notice(earlier)));
        }
        // The reply that streams now still starts at the same row, shifted by what was inserted above it.
        self.reply_from = (self.reply_from + self.entries.len()).saturating_sub(before);
        self.run_from = (self.run_from + self.entries.len()).saturating_sub(before);
        self.scroll.rows_inserted_above();
        self.selection = None;
        self.cap_loaded(keep);
    }

    /// Rebuilds the rosters from the tool results of `messages`, the last `todo` result winning and
    /// every `task` result folded into the child roster. A tool result is the snapshot from when
    /// its call returned, so the children it left `running` are settled from the ledger beside
    /// `session_file`.
    pub fn seed_rosters(&mut self, messages: &[Message], session_file: Option<&Path>) {
        self.rosters.seed(messages, session_file);
    }

    /// Takes the compactions a session's entries record, so a replay can name each summary's time
    /// and sizes. A handoff is left out, because it draws its own notice. When the newest compaction,
    /// handoffs included, is not the one last noted, the text `/back` saved places in is no longer
    /// the transcript's, so the chat's own saved places are dropped. The window holds only the
    /// newest entries, so an older compaction leaving it is not a change: only a newer one is.
    pub fn note_compactions(&mut self, entries: &[SessionEntry]) {
        let newest = entries.iter().rev().find_map(|entry| match entry {
            SessionEntry::Compaction(compaction) => Some(compaction.id.as_str()),
            _ => None,
        });
        // A window holding no compaction says nothing about the one it held before.
        if let Some(newest) = newest
            && self.compaction_seen.as_deref() != Some(newest)
        {
            self.compaction_seen = Some(newest.to_owned());
            match &mut self.readonly {
                Some(child) => child.parent_return.clear(),
                None => self.catchup_return.clear(),
            }
        }
        self.turn_sums.seed(session_usage(entries).totals);
        self.fixed_note =
            frank_session::session::entries::fixed_note_in_force(entries).map(str::to_owned);
        self.compactions = entries
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::Compaction(compaction)
                    if !compaction
                        .method
                        .as_ref()
                        .is_some_and(CompactionMethod::is_handoff) =>
                {
                    Some(CompactionFact::new(
                        &compaction.timestamp,
                        compaction.tokens_before,
                        compaction.tokens_after,
                    ))
                }
                _ => None,
            })
            .collect();
    }

    /// The transcript row for one compaction: the theme's template with the time on the transcript
    /// clock and both sizes filled in.
    pub(super) fn compaction_row(&self, fact: &CompactionFact) -> String {
        let at = i64::try_from(fact.at_ms)
            .ok()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        let after = fact
            .after
            .map_or_else(|| self.texts.compaction_after_unknown.clone(), group_digits);
        self.texts
            .compaction_row
            .replace(
                "{when}",
                &stamp(self.zone, at, &self.texts.compaction_when_format),
            )
            .replace("{before}", &group_digits(fact.before))
            .replace("{after}", &after)
    }

    /// Draws the newest noted compaction as a row at the end of the transcript, where a manual
    /// `/compact` or an auto-compaction has just run. The replay draws the same row where the summary
    /// sits when that summary is in the window, so a row already drawn is not drawn again.
    pub fn push_last_compaction(&mut self) {
        if let Some(fact) = self.compactions.last().cloned() {
            let entry = compaction_note(&self.compaction_row(&fact));
            let drawn = self.entries.iter().any(|existing| *existing == entry);
            if !drawn {
                self.push_notice_as(entry, false);
            }
        }
    }

    /// Draws the fixed-context note in force at the end. Only `replace_history` calls it, after it has
    /// cleared the rows, so the note is never drawn twice.
    fn push_fixed_note(&mut self) {
        if let Some(note) = self.fixed_note.clone() {
            self.push_notice_as(fixed_context_note(&note), false);
        }
    }
}
