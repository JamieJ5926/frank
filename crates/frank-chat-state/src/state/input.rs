use super::composer::Message;
use super::*;

impl InputBuffer {
    /// Replaces the UTF-16 range `from..to` of the text (lines joined by `\n`) with `text`, as one undo step, and puts
    /// the caret at UTF-16 `cursor`, or after the inserted text when `cursor` is None. A caret-only edit (`from == to`
    /// with empty `text`) moves the caret and adds no undo step. Returns false, with nothing changed,
    /// when an offset is past the text or inside a surrogate pair. Tern's `edit` events name their range this way.
    pub fn splice_utf16(&mut self, from: usize, to: usize, text: &str, cursor: Option<usize>) -> bool {
        let joined = self.lines().join("\n");
        let (Some(start), Some(end)) = (utf16_byte(&joined, from), utf16_byte(&joined, to)) else {
            return false;
        };
        if start > end {
            return false;
        }
        let next = format!("{}{}{}", &joined[..start], text, &joined[end..]);
        let at = match cursor {
            Some(units) => match utf16_byte(&next, units) {
                Some(at) => at,
                None => return false,
            },
            None => start + text.len(),
        };
        let row = next[..at].matches('\n').count();
        let line_start = next[..at].rfind('\n').map_or(0, |newline| newline + 1);
        if from == to && text.is_empty() {
            self.move_caret(row, at - line_start);
        } else {
            let lines = next.split('\n').map(str::to_owned).collect();
            self.replace(lines, row, at - line_start);
        }
        true
    }
}

/// The byte offset of the UTF-16 offset `at` in `text`. `None` when `at` is past the end or inside a surrogate pair.
fn utf16_byte(text: &str, at: usize) -> Option<usize> {
    let mut units = 0;
    for (byte, c) in text.char_indices() {
        if units == at {
            return Some(byte);
        }
        units += c.len_utf16();
        if units > at {
            return None;
        }
    }
    (units == at).then_some(text.len())
}

/// Whether the draft's first line is a slash command line.
pub(super) fn starts_command(input: &InputBuffer) -> bool {
    input.lines()[0].trim_start().starts_with('/')
}

/// The popup under the input. `Complete` is the slash-command list and holds the prefix the
/// completion replaces. `Pick` holds a picker: `items` is the full set and `list` the rows whose
/// search text matches `query`. `Settings` is the `/settings` picker, which the input filters.
/// `drawer` on `Complete` and `Scanning` is the popup's provenance: the buffer it was opened for
/// (the drawer's draft when true, else the main input), so a focus toggle cannot apply it to the
/// other buffer.
#[derive(Debug)]
pub enum Overlay {
    Closed,
    Complete {
        list: SelectList,
        prefix: String,
        drawer: bool,
    },
    Pick {
        kind: Pick,
        list: SelectList,
        /// The filter text. While the picker is open the chat input shows the same text.
        query: String,
        /// The value the picker highlights while the query is empty.
        current: String,
        items: Vec<PickRow>,
    },
    Settings(Box<cmd_settings::Picker>),
    /// The `/plan-review` overlay. It takes the chat area while open.
    PlanReview(PlanReview),
    /// The `/tree` browser. It takes the chat body while open.
    Tree {
        list: Box<TreeList>,
    },
    /// An `@` lookup running off the UI thread. It draws nothing; the answer opens `Complete`
    /// when the draft still reads as `lines` with the cursor at `cursor`.
    Scanning {
        generation: u64,
        lines: Vec<String>,
        cursor: (usize, usize),
        drawer: bool,
    },
    /// The `/home` view of daemon sessions and agents. It takes the chat body while open.
    Home(Box<crate::home::HomeView>),
    /// The `/studio` overlay: a settings list and a mini mockup of the selected component.
    Studio(Box<crate::cmd_studio::View>),
    /// The `/annotate` overlay: the uncommitted diff, hunk by hunk, with the notes taken.
    Annotate(Box<crate::annotate::AnnotateView>),
}

/// The input box's magic-keyword ranges, cached against the words and the input they came from.
#[derive(Debug, Default)]
pub(super) struct KeywordPaint {
    words: Vec<String>,
    /// The input's `edits()` count when `ranges` was computed; None before the first computation.
    edits: Option<u64>,
    ranges: Vec<Vec<(usize, usize)>>,
}

/// Removes the first queued message equal to `text`. False when none matches.
pub(super) fn take_first(queue: &mut Vec<String>, text: &str) -> bool {
    let Some(index) = queue.iter().position(|queued| queued == text) else {
        return false;
    };
    queue.remove(index);
    true
}

/// What the `/resume` picker adds to its rows: the scope the list reads, and the rows whose
/// transcripts hold the query, appended after the fuzzy matches.
#[derive(Clone, Copy)]
pub(super) struct SessionView<'a> {
    pub all_projects: bool,
    pub body: &'a [PickRow],
    /// A body search is in flight, so an empty list reads as searching, not as no session.
    pub searching: bool,
}

/// The rows of `items` whose search text matches `query`, best match first, as pi's fuzzy filter. A
/// model query ranks the rows whose own id matches it above the rows only the provider or the
/// name matched. A query that is a prefix of `default` puts the default rows first, as pi's model
/// selector does. The row the chat is on stays listed after the matches, so a query never hides
/// where the chat is. A query that matches nothing shows one empty-state row. Its value is empty,
/// which no real row has, so `take_pick` never chooses it. The row whose value is `highlight` is
/// highlighted; an empty `highlight` leaves the top row. The list ends in the kind's hint row.
pub(super) fn pick_list(
    kind: Pick,
    items: &[PickRow],
    query: &str,
    highlight: &str,
    max_visible: usize,
    texts: &chat_theme::Look,
    session: SessionView<'_>,
) -> SelectList {
    let all_projects = session.all_projects;
    let mut matched = fuzzy_filter(items, query, |row: &PickRow| row.search.clone());
    if kind == Pick::Session {
        // A query holding a double quote is a phrase the transcripts answer alone; otherwise the
        // fuzzy matches come first, then the transcript matches they do not already list.
        if query.contains('"') {
            matched = session.body.to_vec();
        } else {
            let extra: Vec<PickRow> = session
                .body
                .iter()
                .filter(|row| !matched.iter().any(|m| m.item.value == row.item.value))
                .cloned()
                .collect();
            matched.extend(extra);
        }
    }
    let normalized = query.trim().to_lowercase();
    if kind == Pick::Model && !normalized.is_empty() {
        matched = id_matches_first(matched, query.trim());
    }
    if !normalized.is_empty() && "default".starts_with(&normalized) {
        let mut rows: Vec<PickRow> = items.iter().filter(|row| row.default).cloned().collect();
        rows.extend(matched.into_iter().filter(|row| !row.default));
        matched = rows;
    }
    let mut rows: Vec<SelectItem> = matched.iter().map(|row| row.item.clone()).collect();
    let empty = rows.is_empty();
    if empty {
        rows.push(SelectItem {
            hint: None,
            directory: false,
            value: String::new(),
            label: if kind == Pick::Session && session.searching {
                texts.session_searching_text.clone()
            } else {
                kind.empty_label(texts, all_projects, !query.trim().is_empty())
                    .to_owned()
            },
            description: None,
        });
    }
    if !normalized.is_empty() {
        rows.extend(
            items
                .iter()
                .filter(|row| {
                    row.current && !matched.iter().any(|m| m.item.value == row.item.value)
                })
                .map(|row| row.item.clone()),
        );
    }
    let mut list = SelectList::new(rows, max_visible);
    if matches!(kind, Pick::Session | Pick::Fork) {
        list = list.with_marker(texts.session_picker_cursor.clone());
    }
    if kind == Pick::Model {
        list = list.with_primary_max(texts.model_picker_name_max);
    }
    let hint = match kind {
        Pick::Model => &texts.model_pick_hint,
        Pick::Theme => &texts.theme_pick_hint,
        Pick::Profile => &texts.profile_pick_hint,
        _ => &texts.pick_hint,
    };
    if !hint.is_empty() {
        list = list.with_hint(hint.clone());
    }
    list.select_best_match(highlight);
    list
}

/// `rows` with the ones whose id matches every word of `query` first, best id score first; the
/// rest keep the order they came in. A query with a `/` is matched against the whole
/// `provider/id` value.
pub(super) fn id_matches_first(rows: Vec<PickRow>, query: &str) -> Vec<PickRow> {
    let id_of = |row: &PickRow| -> String {
        if query.contains('/') {
            row.item.value.clone()
        } else {
            row.item
                .value
                .split_once('/')
                .map_or(row.item.value.clone(), |(_, id)| id.to_owned())
        }
    };
    let mut by_id: Vec<(f64, PickRow)> = Vec::new();
    let mut rest: Vec<PickRow> = Vec::new();
    for row in rows {
        let id = id_of(&row);
        let score = query.split_whitespace().try_fold(0.0, |total, word| {
            let found = frank_tui::fuzzy_match(word, &id);
            found.matches.then_some(total + found.score)
        });
        match score {
            Some(score) => by_id.push((score, row)),
            None => rest.push(row),
        }
    }
    by_id.sort_by(|a, b| a.0.total_cmp(&b.0));
    by_id.into_iter().map(|(_, row)| row).chain(rest).collect()
}

impl ChatState {
    /// Puts `text` in the input box with the cursor at its end.
    /// Recomputes the input box's magic-keyword ranges when the words or the input changed since
    /// the last frame, so a still input costs one compare per frame.
    pub fn sync_keywords(&mut self, words: &[String]) {
        if self.keywords.words == words && self.keywords.edits == Some(self.input.edits()) {
            return;
        }
        let lines = self.input.lines();
        let needles: Vec<&str> = words.iter().map(String::as_str).collect();
        let cwd = std::env::current_dir().ok();
        let ranges = lines
            .iter()
            .map(|line| {
                let mut found: Vec<(usize, usize)> = frank_runtime::magic::ranges(line, &needles)
                    .into_iter()
                    .map(|range| (range.start, range.end))
                    .collect();
                // A readable `@path` is attached on send, so it is painted like a keyword.
                if let Some(cwd) = &cwd {
                    found.extend(
                        frank_headless::run::chat_mentions(line, cwd)
                            .into_iter()
                            .map(|mention| (mention.range.start, mention.range.end)),
                    );
                    found.sort_unstable();
                }
                found
            })
            .collect();
        self.keywords.words = words.to_vec();
        self.keywords.edits = Some(self.input.edits());
        self.keywords.ranges = ranges;
    }

    /// The input box's magic-keyword ranges, one list per line of the input.
    pub fn keyword_ranges(&self) -> &[Vec<(usize, usize)>] {
        &self.keywords.ranges
    }

    pub fn set_input_text(&mut self, text: &str) {
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let row = lines.len() - 1;
        let col = lines[row].len();
        self.input.replace(lines, row, col);
    }

    /// Sets the input text and puts the caret at `caret` (row, column in chars), which the caller
    /// takes from the text's lines.
    pub fn set_input_text_at(&mut self, text: &str, caret: (usize, usize)) {
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let (row, col) = caret;
        let byte_col = lines[row]
            .char_indices()
            .nth(col)
            .map_or(lines[row].len(), |(byte, _)| byte);
        self.input.replace(lines, row, byte_col);
    }

    /// Takes the input as a message: its trimmed text and the pictures of its markers, in marker
    /// order. `None` when the text is blank after trimming; the transcript is untouched.
    pub fn take_message(&mut self) -> Option<(String, Vec<frank_types::ImageContent>)> {
        if !self.input.expanded().trim().is_empty() {
            self.input.remember(self.input_history_limit);
        }
        let message = self.input.take_message();
        let text = message.text();
        if text.trim().is_empty() {
            return None;
        }
        // A command (the first non-blank character is `/`) is trimmed whole so a leading space does
        // not stop it expanding. Other text only loses the blank lines above it and its trailing
        // whitespace: the first line keeps its indentation.
        let trimmed = if text.trim_start().starts_with('/') {
            text.trim()
        } else {
            let lead = text.len() - text.trim_start().len();
            let start = text[..lead].rfind('\n').map_or(0, |at| at + 1);
            text[start..].trim_end()
        };
        Some((trimmed.to_owned(), message.into_images()))
    }

    /// `take_message` for an input that takes no pictures, such as a label.
    pub fn take_input_text(&mut self) -> Option<String> {
        self.take_message().map(|(text, _)| text)
    }

    /// Take the input as a message and draw its row. `None` when it is blank.
    pub fn submit(&mut self) -> Option<(String, Vec<frank_types::ImageContent>)> {
        let (text, images) = self.take_message()?;
        self.persist_prompt(&text);
        self.push_user(&text);
        // The user's own message always shows: a view scrolled up follows to the end again.
        self.scroll.go_bottom();
        Some((text, images))
    }

    /// Writes a sent prompt to the history file, and warns when an earlier write failed. A queued
    /// steering or follow-up message is a sent prompt too.
    pub fn persist_prompt(&mut self, text: &str) {
        let Some(log) = &mut self.prompt_log else {
            return;
        };
        log.record(text);
        if let Some(warning) = log.failure() {
            self.push_warning(warning);
        }
    }

    /// Queues `text` as a steering message for the running reply, with the pictures sent with it,
    /// under the submission id the daemon echoes when the message lands. It reaches the transcript
    /// when the loop delivers it.
    pub fn queue_steer(&mut self, client_id: String, text: String, id: Option<String>, images: Vec<frank_types::ImageContent>) {
        self.steer_ids.push((client_id, text.clone()));
        self.own_row(true, &text, id, images);
        self.steering.push(text);
    }

    fn own_row(&mut self, steer: bool, queued: &str, id: Option<String>, images: Vec<frank_types::ImageContent>) {
        self.queued_rows.push(QueuedRow {
            steer,
            queued: queued.to_owned(),
            id,
            message: Message::from_images(queued, images),
        });
    }

    /// Notes the id the daemon echoed for the submission that landed as `text`, so the queued row
    /// is retired by id rather than by matching text.
    pub fn note_landed(&mut self, client_id: String, text: String) {
        self.landed.push((client_id, text));
    }

    /// The queued text of the steering message submitted under `client_id`, taken off the id list.
    pub(super) fn take_steer_id(&mut self, client_id: &str) -> Option<String> {
        let at = self.steer_ids.iter().position(|(id, _)| id == client_id)?;
        Some(self.steer_ids.remove(at).1)
    }

    /// The id of the submission that landed as `text`, taken off the echo list.
    pub(super) fn take_landed(&mut self, text: &str) -> Option<String> {
        let at = self.landed.iter().position(|(_, landed)| landed == text)?;
        Some(self.landed.remove(at).0)
    }

    pub fn queue_follow_up(&mut self, text: String, id: Option<String>, images: Vec<frank_types::ImageContent>) {
        self.own_row(false, &text, id, images);
        self.follow_up.push(text);
    }

    /// Replaces both queued-row lists with the session's own, after another client changed them.
    /// A submission id whose text the daemon no longer queues is dropped, since nothing will echo it.
    pub fn adopt_queue(&mut self, steers: Vec<String>, follow_ups: Vec<String>) {
        // A promotion is an owned follow-up whose text left `follow_ups` and appears in `steers`
        // beyond the steers this chat already owned: a follow-up whose text merely equals a
        // steering row's text was never promoted, and stays a follow-up.
        let mut spare: Vec<&str> = steers.iter().map(String::as_str).collect();
        for row in self.queued_rows.iter().filter(|row| row.steer) {
            if let Some(at) = spare.iter().position(|&text| text == row.queued) {
                spare.remove(at);
            }
        }
        let mut left: Vec<&str> = follow_ups.iter().map(String::as_str).collect();
        for row in self.queued_rows.iter_mut().filter(|row| !row.steer) {
            if let Some(at) = left.iter().position(|&text| text == row.queued) {
                left.remove(at);
            } else if let Some(at) = spare.iter().position(|&text| text == row.queued) {
                spare.remove(at);
                row.steer = true;
            }
        }
        self.steer_ids.retain(|(_, text)| steers.contains(text));
        self.steering = steers;
        self.follow_up = follow_ups;
        self.retain_queued();
    }

    /// Keeps the owned rows the mirrors still hold, one per queued copy, the oldest first, in the
    /// mirrors' order. A row delivered or dequeued elsewhere goes, with its pictures.
    pub(super) fn retain_queued(&mut self) {
        let mut left = std::mem::take(&mut self.queued_rows);
        for (steer, mirror) in [(true, &self.steering), (false, &self.follow_up)] {
            for text in mirror {
                if let Some(at) = left.iter().position(|row| row.steer == steer && row.queued == *text) {
                    self.queued_rows.push(left.remove(at));
                }
            }
        }
    }

    /// Sets the popup overlay, starting the popup effect when it opens from none.
    pub fn set_popup(&mut self, overlay: Overlay) {
        let was_open = self.popup().is_some();
        self.overlay = overlay;
        if !was_open && self.popup().is_some() {
            self.sidebar.fx_trigger(FxSurface::PopupOpen, None);
        }
    }

    pub fn popup(&self) -> Option<&SelectList> {
        match &self.overlay {
            Overlay::Closed => None,
            Overlay::Complete { list, .. } | Overlay::Pick { list, .. } => Some(list),
            Overlay::Settings(picker) => Some(picker.list()),
            Overlay::PlanReview(_) => None,
            Overlay::Tree { .. } => None,
            Overlay::Scanning { .. } => None,
            Overlay::Home(_) => None,
            Overlay::Studio(_) => None,
            Overlay::Annotate(_) => None,
        }
    }

    /// Like `popup`, but a `Complete` or `Scanning` overlay opened for the other buffer (its
    /// `drawer` provenance differs from `self.side.focus`) reads as closed, so a drawer popup
    /// is not drawn while the main input is focused (and vice versa).
    pub fn popup_for_focus(&self) -> Option<&SelectList> {
        match &self.overlay {
            Overlay::Complete { drawer, .. } | Overlay::Scanning { drawer, .. }
                if *drawer != self.side.focus =>
            {
                None
            }
            _ => self.popup(),
        }
    }

    /// Whether the open popup lists `@` file mentions: a `Complete` whose prefix starts with `@`.
    pub fn popup_is_files(&self) -> bool {
        matches!(&self.overlay, Overlay::Complete { prefix, .. } if prefix.starts_with('@'))
    }

    /// Adds the dequeue key's status line: how many queued messages went back to the input.
    pub fn push_dequeue_notice(&mut self, restored: usize) {
        self.flush_stream();
        let text = match restored {
            0 => self.texts.dequeue_none_notice.clone(),
            1 => self.texts.dequeue_one_notice.clone(),
            n => fill(
                &self.texts.dequeue_many_notice,
                &[("count", n.to_string().as_str())],
            ),
        };
        // The user's own key press: it draws plain even while a harness turn is open.
        self.push_row_as(Entry::Notice(text), TurnFold::Plain);
    }

    /// Puts every message this chat queued back into the input, steering first and ahead of the
    /// typed text, and empties those rows from the mirror. A message another client queued stays
    /// queued and drawn. Returns how many were restored; the input is left alone at zero.
    pub fn restore_queued_to_input(&mut self) -> usize {
        let messages = self.take_own_queued();
        let restored = messages.len();
        if restored > 0 {
            self.put_back(messages, "\n\n");
        }
        restored
    }

    /// What the dequeue key asks the daemon to drop: the ids of the messages this chat queued that are
    /// still waiting and were answered with one, and the texts of the rest (a daemon that names no id).
    pub fn own_queued(&self) -> frank_rpc::protocol::QueuedTexts {
        let listed = |steer: bool, by_id: bool| -> Vec<String> {
            let rows = self.queued_rows.iter().filter(|row| row.steer == steer && row.id.is_some() == by_id);
            rows.map(|row| row.id.clone().unwrap_or_else(|| row.queued.clone())).collect()
        };
        frank_rpc::protocol::QueuedTexts {
            steering: listed(true, false),
            follow_up: listed(false, false),
            steering_ids: listed(true, true),
            follow_up_ids: listed(false, true),
        }
    }

    /// This chat's own queued messages with their pictures, steering and follow-ups, which a refresh
    /// snapshot saves. A message another client queued is its sender's.
    pub fn own_messages(&self) -> (Vec<Message>, Vec<Message>) {
        let messages = |steer: bool| -> Vec<Message> {
            let rows = self.queued_rows.iter().filter(|row| row.steer == steer);
            rows.map(|row| row.message.clone()).collect()
        };
        (messages(true), messages(false))
    }

    /// Makes a refresh snapshot's queued `message` this chat's own again when the daemon still
    /// queues it, so it is not sent a second time. Each queued copy is claimed once, so a text sent
    /// twice needs two. A follow-up may have been promoted to the steers. `false` when no unclaimed
    /// copy is queued.
    pub fn reclaim_queued(&mut self, steer: bool, message: &Message) -> bool {
        let saved = message.text();
        // The row's own text gained a marker for each picture the queued text does not name.
        let images = message.clone().into_images();
        let kinds: &[bool] = if steer { &[true] } else { &[false, true] };
        for &kind in kinds {
            let mirror = if kind { &self.steering } else { &self.follow_up };
            let found = mirror.iter().find(|&queued| {
                let held = mirror.iter().filter(|other| *other == queued).count();
                let claimed = self
                    .queued_rows
                    .iter()
                    .filter(|row| row.steer == kind && row.queued == *queued)
                    .count();
                held > claimed && Message::from_images(queued, images.clone()).text() == saved
            });
            if let Some(queued) = found.cloned() {
                self.queued_rows.push(QueuedRow { steer: kind, queued, id: None, message: message.clone() });
                return true;
            }
        }
        false
    }

    /// Takes the queued messages this chat owns that the daemon dropped off the mirror and its rows, and
    /// returns them, steering first. A row answered with an id is taken by its id in `dropped.steering_ids`
    /// or `dropped.follow_up_ids`; a row with no id by its text in `dropped.steering` or `dropped.follow_up`.
    /// Each listed entry takes one own row, oldest first. A message another client queued, or one the loop
    /// already ran (so not listed), stays queued and drawn.
    pub fn take_dropped_queued(&mut self, dropped: &frank_rpc::protocol::QueuedTexts) -> Vec<Message> {
        let texts = |steer: &[String], follow: &[String]| -> Vec<(bool, String)> {
            steer.iter().map(|text| (true, text.clone())).chain(follow.iter().map(|text| (false, text.clone()))).collect()
        };
        let mut listed = texts(&dropped.steering, &dropped.follow_up);
        let mut listed_ids = texts(&dropped.steering_ids, &dropped.follow_up_ids);
        let mut taken = Vec::new();
        for row in std::mem::take(&mut self.queued_rows) {
            let at = match &row.id {
                Some(id) => listed_ids.iter().position(|(steer, held)| *steer == row.steer && held == id),
                None => listed.iter().position(|(steer, text)| *steer == row.steer && *text == row.queued),
            };
            let by_id = row.id.is_some();
            match at {
                Some(at) if by_id => {
                    listed_ids.remove(at);
                    taken.push(row);
                }
                Some(at) => {
                    listed.remove(at);
                    taken.push(row);
                }
                None => self.queued_rows.push(row),
            }
        }
        taken.sort_by_key(|row| !row.steer);
        for row in &taken {
            if row.steer {
                if let Some(at) = self.steer_ids.iter().position(|(_, text)| *text == row.queued) {
                    self.steer_ids.remove(at);
                }
                take_first(&mut self.steering, &row.queued);
            } else {
                take_first(&mut self.follow_up, &row.queued);
            }
        }
        taken.into_iter().map(|row| row.message).collect()
    }

    /// Takes this chat's own queued messages off the mirror without putting them into the input,
    /// steering first. A message another client queued stays queued and drawn.
    pub fn take_own_queued(&mut self) -> Vec<Message> {
        self.steer_ids.clear();
        let mut rows = std::mem::take(&mut self.queued_rows);
        rows.sort_by_key(|row| !row.steer);
        rows.retain(|row| {
            let mirror = if row.steer { &mut self.steering } else { &mut self.follow_up };
            take_first(mirror, &row.queued)
        });
        rows.into_iter().map(|row| row.message).collect()
    }

    /// Puts a refresh snapshot's scroll back on the transcript. This is the restore side of a
    /// refresh snapshot. A view that was following the end is pinned to it again. A detached view
    /// returns to its offset, and the next paint clamps the offset into the last full page.
    pub fn restore_scroll(&mut self, follow: bool, offset: u32) {
        if follow {
            self.scroll.go_bottom();
        } else {
            self.scroll.set_offset(offset as usize);
        }
    }

    /// The queued messages and the hints naming the dequeue and promote keys, as the chat screen
    /// draws them above the input. A key label of `""` means the action is unbound, so its hint
    /// is left out; the promote hint is also left out while no follow-up is queued.
    pub fn pending_rows<'a>(&'a self, dequeue_key: &str, promote_key: &str) -> PendingRows<'a> {
        let hint =
            |template: &str, key: &str| fill(template, &[("key", &format_key_text(key, true))]);
        let mut hints = Vec::new();
        if !self.follow_up.is_empty() && !promote_key.is_empty() {
            hints.push(hint(&self.texts.pending_promote_hint, promote_key));
        }
        if !dequeue_key.is_empty() {
            hints.push(hint(&self.texts.pending_dequeue_hint, dequeue_key));
        }
        PendingRows {
            steering: &self.steering,
            follow_up: &self.follow_up,
            hints,
        }
    }

    /// Moves the newest queued follow-up to the end of the steering mirror, as the daemon's
    /// `promote_follow_up` does to the agent's queues. `false` when no follow-up is queued.
    pub fn promote_newest_follow_up(&mut self) -> bool {
        let Some(text) = self.follow_up.pop() else {
            return false;
        };
        // The newest mirror row is promoted. A foreign one (another client's follow-up after
        // ours) moves no owned row.
        if let Some(at) = self.queued_rows.iter().rposition(|row| !row.steer)
            && self.queued_rows[at].queued == text
        {
            let mut row = self.queued_rows.remove(at);
            row.steer = true;
            self.queued_rows.push(row);
        }
        self.steering.push(text);
        true
    }
}
