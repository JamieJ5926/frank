//! The transcript views a client is sent a window of. A view lists the serialized length of each of
//! its items, memoized per entry, and builds only the run the caller's window keeps.
//!
//! An entry never changes after its append within one epoch, so its lengths are kept. What depends
//! on other entries (the branch, the compaction window, orphaned tool results, brief amendments,
//! tool result prunes) is derived again on every call; a pruned length is kept per prune entry.

use serde_json::json;

use super::*;

/// A list a client is sent the newest run of.
pub enum TranscriptView<'a> {
    /// The messages of `build_session_context`.
    Context { bash_run_cap: Option<usize> },
    /// The messages of `branch_messages`.
    Branch,
    /// The branch's tool results the predicate accepts. Its answer is memoized per entry, so every
    /// caller passes the same rule.
    Results(&'a dyn Fn(&ToolResultMessage) -> bool),
    /// The branch's entries that are not messages.
    Controls,
    /// Every entry, in file order.
    Tree,
    /// The rows of `user_messages`, as `{id, text}`.
    Forks,
}

/// Marks a measured entry that has no item in the view. A stored zero is "not measured".
const ABSENT: u32 = u32::MAX;

/// What is kept of one entry.
#[derive(Clone, Copy, Default)]
struct Sizes {
    /// The entry's JSON length, in `Controls` and `Tree`.
    entry: u32,
    /// The JSON length of the message the entry gives.
    message: u32,
    /// The JSON length of the entry's fork row.
    fork: u32,
    /// A tool result: 1 when a `Results` predicate accepts it, else `ABSENT`. A call: `ABSENT`
    /// when `newest_call`'s predicate rejects it.
    accepted: u32,
    /// A tool result's call, as one more than its number in `ViewMemo::call_numbers`.
    call: u32,
    /// The message time of a tool result or reply, which a prune record names it by.
    at: u64,
}

/// The memo behind the views, parallel to the slots.
#[derive(Default)]
pub(super) struct ViewMemo {
    epoch: u64,
    /// The cap the `Context` lengths of `!` runs were measured under.
    bash_run_cap: Option<usize>,
    slots: Vec<Sizes>,
    call_numbers: HashMap<String, u32>,
    /// The call numbers each measured assistant reply makes, by slot.
    calls: HashMap<usize, Box<[u32]>>,
    /// The length of each pruned message, by slot, with the slot of the prune entry it was
    /// measured under.
    pruned: HashMap<usize, (usize, u32)>,
    /// `branch_slots(None)` as walked for `branch_leaf` over `branch_len` slots.
    branch: Vec<usize>,
    branch_leaf: Option<String>,
    branch_len: usize,
}

impl ViewMemo {
    fn call_number(&mut self, id: &str) -> u32 {
        if let Some(&number) = self.call_numbers.get(id) {
            return number;
        }
        let number = self.call_numbers.len() as u32;
        self.call_numbers.insert(id.to_owned(), number);
        number
    }
}

fn kept_len(len: usize) -> u32 {
    u32::try_from(len).map_or(ABSENT - 1, |len| len.min(ABSENT - 1))
}

/// The entry's id and text when it is a user message with non-blank text, which a fork can start from.
pub(super) fn user_row(entry: &SessionEntry) -> Option<(&str, String)> {
    let SessionEntry::Message(message) = entry else {
        return None;
    };
    let Message::User(user) = &message.message else {
        return None;
    };
    let text = user_message_text(&user.content);
    (!text.trim().is_empty()).then(|| (message.id.as_str(), text))
}

fn fork_value(entry: &SessionEntry) -> Option<Value> {
    user_row(entry).map(|(id, text)| json!({"id": id, "text": text}))
}

/// One item of a view's run.
enum Item {
    /// Built from the entry at `index`: its message `sub`, for a context view.
    Slot { index: usize, sub: usize },
    /// A message a brief amendment or a prune already rebuilt.
    Built(Message),
}

/// The item of `view` that `entry` gives.
fn item_of(view: &TranscriptView<'_>, entry: &SessionEntry, sub: usize) -> Result<Value> {
    Ok(match (view, entry) {
        (TranscriptView::Forks, _) => fork_value(entry).unwrap_or_default(),
        (TranscriptView::Controls | TranscriptView::Tree, _) => serde_json::to_value(entry)?,
        (_, SessionEntry::Message(entry)) => serde_json::to_value(&entry.message)?,
        (TranscriptView::Context { bash_run_cap }, _) => {
            serde_json::to_value(&context_messages(entry, 0, *bash_run_cap)[sub])?
        }
        _ => bail!("session entry {} is not a message", entry.id()),
    })
}

impl SessionManager {
    /// The items of each of `views` from the index `first` answers, given the view's place in
    /// `views` and the serialized length of every item, oldest first. An entry measured by an
    /// earlier call is not read again unless an item of a returned run is made from it, and then
    /// it is read and parsed once for all the runs.
    pub fn view_tails(
        &self,
        views: &[TranscriptView<'_>],
        first: &mut dyn FnMut(usize, &[usize]) -> usize,
    ) -> Result<Vec<Vec<Value>>> {
        let mut built = Vec::with_capacity(views.len());
        // Each item still to build, as its slot, its view, its place in the run and `sub`.
        let mut wanted: Vec<(usize, usize, usize, usize)> = Vec::new();
        {
            let mut memo = self.views.borrow_mut();
            let memo = &mut *memo;
            self.refresh_views(memo);
            for (number, view) in views.iter().enumerate() {
                let first = &mut |lengths: &[usize]| first(number, lengths);
                let run = match view {
                    TranscriptView::Context { bash_run_cap } => {
                        self.context_run(memo, *bash_run_cap, first)?
                    }
                    _ => self.entry_run(memo, view, first)?,
                };
                let mut items = vec![Value::Null; run.len()];
                for (place, item) in run.into_iter().enumerate() {
                    match item {
                        Item::Slot { index, sub } => wanted.push((index, number, place, sub)),
                        Item::Built(message) => items[place] = serde_json::to_value(message)?,
                    }
                }
                built.push(items);
            }
            self.forget_resident_sizes(memo);
        }
        wanted.sort_unstable();
        let by_slot = || wanted.chunk_by(|a, b| a.0 == b.0);
        let indices: Vec<usize> = by_slot().map(|items| items[0].0).collect();
        let mut groups = by_slot();
        self.visit_bodies(&indices, |entry| {
            for &(_, number, place, sub) in groups.next().into_iter().flatten() {
                built[number][place] = item_of(&views[number], entry, sub)?;
            }
            Ok(())
        })?;
        Ok(built)
    }

    /// The newest call on the branch `accept` takes. A rejection is memoized per entry, so every
    /// caller passes the same rule, and a later call reads no rejected body again.
    pub fn newest_call(&self, accept: &dyn Fn(&Call) -> bool) -> Result<Option<Call>> {
        let mut memo = self.views.borrow_mut();
        let memo = &mut *memo;
        self.refresh_views(memo);
        let mut file = None;
        let mut found = None;
        for &index in memo.branch.iter().rev() {
            if self.slots[index].head.kind != Kind::Call || memo.slots[index].accepted == ABSENT {
                continue;
            }
            if let SessionEntry::Call(entry) = &*self.body_with(index, &mut file)?
                && accept(&entry.call)
            {
                found = Some(entry.call.clone());
                break;
            }
            memo.slots[index].accepted = ABSENT;
        }
        self.forget_resident_sizes(memo);
        Ok(found)
    }

    fn refresh_views(&self, memo: &mut ViewMemo) {
        if memo.epoch != self.epoch {
            *memo = ViewMemo {
                epoch: self.epoch,
                ..ViewMemo::default()
            };
        }
        memo.slots.resize(self.slots.len(), Sizes::default());
        if memo.branch_len != self.slots.len() || memo.branch_leaf != self.leaf_id {
            memo.branch = self.branch_slots(None);
            memo.branch_leaf.clone_from(&self.leaf_id);
            memo.branch_len = self.slots.len();
        }
    }

    /// A body still held in memory ahead of the file is measured again next time, when it may be
    /// read back from its line.
    fn forget_resident_sizes(&self, memo: &mut ViewMemo) {
        if self.file.is_none() {
            return;
        }
        for (index, (slot, sizes)) in self.slots.iter().zip(&mut memo.slots).enumerate() {
            if slot.body.is_some() && !slot.head.kind.keeps_body() {
                *sizes = Sizes::default();
                memo.pruned.remove(&index);
            }
        }
    }

    /// Measures the message entry at `index`: its length, the calls a reply makes, the call a tool
    /// result answers, and `roster`'s answer when one is given.
    fn measure_message(
        &self,
        memo: &mut ViewMemo,
        index: usize,
        roster: Option<&dyn Fn(&ToolResultMessage) -> bool>,
        file: &mut Option<File>,
    ) -> Result<Sizes> {
        let mut sizes = memo.slots[index];
        let wants_roster = roster.is_some() && sizes.accepted == 0;
        if sizes.message != 0 && !wants_roster {
            return Ok(sizes);
        }
        let entry = self.body_with(index, file)?;
        let SessionEntry::Message(entry) = &*entry else {
            bail!("session entry {} is not a message", self.slots[index].head.id);
        };
        sizes.message = kept_len(message_json_len(&entry.message));
        match &entry.message {
            Message::Assistant(assistant) => {
                sizes.at = assistant.timestamp;
                let calls: Box<[u32]> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => Some(memo.call_number(&call.id)),
                        _ => None,
                    })
                    .collect();
                memo.calls.insert(index, calls);
            }
            Message::ToolResult(result) => {
                sizes.call = memo.call_number(&result.tool_call_id) + 1;
                sizes.at = result.timestamp;
                if let Some(roster) = roster {
                    sizes.accepted = if roster(result) { 1 } else { ABSENT };
                }
            }
            _ => {}
        }
        memo.slots[index] = sizes;
        Ok(sizes)
    }

    /// The run of a view whose item is made from its entry alone.
    fn entry_run(
        &self,
        memo: &mut ViewMemo,
        view: &TranscriptView<'_>,
        first: &mut dyn FnMut(&[usize]) -> usize,
    ) -> Result<Vec<Item>> {
        let whole_file = matches!(view, TranscriptView::Tree | TranscriptView::Forks);
        let count = if whole_file {
            self.slots.len()
        } else {
            memo.branch.len()
        };
        let mut file = None;
        let mut items = Vec::new();
        let mut lengths = Vec::new();
        for position in 0..count {
            let index = if whole_file {
                position
            } else {
                memo.branch[position]
            };
            let kind = self.slots[index].head.kind;
            let message = matches!(kind, Kind::Message(_));
            let length = match view {
                TranscriptView::Branch if message => {
                    self.measure_message(memo, index, None, &mut file)?.message
                }
                TranscriptView::Results(roster) if kind == Kind::Message(Role::ToolResult) => {
                    let sizes = self.measure_message(memo, index, Some(*roster), &mut file)?;
                    if sizes.accepted == ABSENT {
                        continue;
                    }
                    sizes.message
                }
                TranscriptView::Controls | TranscriptView::Tree
                    if !message || matches!(view, TranscriptView::Tree) =>
                {
                    if memo.slots[index].entry == 0 {
                        let slot = &self.slots[index];
                        memo.slots[index].entry = match slot.span {
                            // A body-free line that ends in its `seq` is measured from its span. An
                            // unknown entry's body keeps `seq`, and a typed entry's body drops it.
                            // Prune entries are always measured, as no proof covers their span.
                            Some(span)
                                if slot.body.is_none()
                                    && span.seq_digits > 0
                                    && kind != Kind::ToolResultPrune =>
                            {
                                let len = if kind == Kind::Unknown {
                                    span.len
                                } else {
                                    span.len - (7 + u64::from(span.seq_digits))
                                };
                                kept_len(len as usize)
                            }
                            _ => {
                                let value =
                                    serde_json::to_value(&*self.body_with(index, &mut file)?)?;
                                kept_len(json_len(&value))
                            }
                        };
                    }
                    memo.slots[index].entry
                }
                TranscriptView::Forks if kind == Kind::Message(Role::User) => {
                    if memo.slots[index].fork == 0 {
                        let entry = self.body_with(index, &mut file)?;
                        memo.slots[index].fork =
                            fork_value(&entry).map_or(ABSENT, |row| kept_len(json_len(&row)));
                    }
                    if memo.slots[index].fork == ABSENT {
                        continue;
                    }
                    memo.slots[index].fork
                }
                _ => continue,
            };
            items.push(index);
            lengths.push(length as usize);
        }
        let start = first(&lengths);
        Ok(items[start..]
            .iter()
            .map(|&index| Item::Slot { index, sub: 0 })
            .collect())
    }

    /// The message item `sub` of the context entry at `index`. Only a compaction, which gives items
    /// at the head of the window alone, has more than item 0.
    fn context_item(
        &self,
        index: usize,
        sub: usize,
        bash_run_cap: Option<usize>,
        file: &mut Option<File>,
    ) -> Result<Message> {
        Ok(match self.body_with(index, file)? {
            Cow::Owned(SessionEntry::Message(entry)) => entry.message,
            entry => context_messages(&entry, 0, bash_run_cap).swap_remove(sub),
        })
    }

    /// The run of the messages of `build_session_context`.
    fn context_run(
        &self,
        memo: &mut ViewMemo,
        bash_run_cap: Option<usize>,
        first: &mut dyn FnMut(&[usize]) -> usize,
    ) -> Result<Vec<Item>> {
        if memo.bash_run_cap != bash_run_cap {
            for (slot, sizes) in self.slots.iter().zip(&mut memo.slots) {
                if matches!(slot.head.kind, Kind::BashExecution { .. }) {
                    sizes.message = 0;
                }
            }
            memo.bash_run_cap = bash_run_cap;
        }
        let heads: Vec<&EntryHead> = memo
            .branch
            .iter()
            .map(|&index| &self.slots[index].head)
            .collect();
        let window = context_window(&heads);
        let mut file = None;
        // Each item as its slot, its place among that entry's messages, and its length.
        let mut items: Vec<(usize, usize, usize)> = Vec::with_capacity(window.len());
        for (position, at) in window.into_iter().enumerate() {
            let index = memo.branch[at];
            match self.slots[index].head.kind {
                Kind::Message(_) => {
                    let sizes = self.measure_message(memo, index, None, &mut file)?;
                    items.push((index, 0, sizes.message as usize));
                }
                Kind::Compaction if position == 0 => {
                    let entry = self.body_with(index, &mut file)?;
                    let messages = context_messages(&entry, position, bash_run_cap);
                    for (sub, message) in messages.iter().enumerate() {
                        items.push((index, sub, message_json_len(message)));
                    }
                }
                Kind::BranchSummary | Kind::BashExecution { .. } => {
                    if memo.slots[index].message == 0 {
                        let entry = self.body_with(index, &mut file)?;
                        memo.slots[index].message = context_messages(&entry, position, bash_run_cap)
                            .first()
                            .map_or(ABSENT, |message| kept_len(message_json_len(message)));
                    }
                    if memo.slots[index].message != ABSENT {
                        items.push((index, 0, memo.slots[index].message as usize));
                    }
                }
                _ => {}
            }
        }

        // A tool result no reply in the window called is left out, as `without_orphaned_tool_results`.
        let mut called = vec![false; memo.call_numbers.len()];
        for (index, _, _) in &items {
            for &number in memo.calls.get(index).map_or(&[][..], |calls| &calls[..]) {
                called[number as usize] = true;
            }
        }
        items.retain(|&(index, _, _)| {
            self.slots[index].head.kind != Kind::Message(Role::ToolResult)
                || called[memo.slots[index].call as usize - 1]
        });

        // The newest prune record of each result and reply of the run, with its entry's slot.
        let records = self.prune_records(&memo.branch)?;
        let mut results = HashMap::new();
        let mut replies = HashMap::new();
        for (entry, record) in &records {
            for result in &record.results {
                let call = memo.call_number(&result.tool_call_id) + 1;
                results.insert((call, result.message_timestamp), (*entry, result));
            }
            for reply in &record.replies {
                replies.insert(reply.message_timestamp, (*entry, reply));
            }
        }
        // What prunes each item that a record names.
        let mut prunes = HashMap::new();
        for (item, (index, sub, length)) in items.iter_mut().enumerate() {
            let sizes = memo.slots[*index];
            let (entry, result, reply) = match self.slots[*index].head.kind {
                Kind::Message(Role::ToolResult) => match results.get(&(sizes.call, sizes.at)) {
                    Some(&(entry, result)) => (entry, Some(result), None),
                    None => continue,
                },
                Kind::Message(Role::Assistant) => match replies.get(&sizes.at) {
                    Some(&(entry, reply)) => (entry, None, Some(reply)),
                    None => continue,
                },
                _ => continue,
            };
            *length = match memo.pruned.get(index) {
                Some(&(of, length)) if of == entry => length as usize,
                _ => {
                    let mut message = self.context_item(*index, *sub, bash_run_cap, &mut file)?;
                    apply_tool_result_prunes(std::slice::from_mut(&mut message), result, reply);
                    let length = message_json_len(&message);
                    memo.pruned.insert(*index, (entry, kept_len(length)));
                    length
                }
            };
            prunes.insert(item, (result, reply));
        }

        // Each amendment rewrites the first user message that still reads as it did before.
        let mut amended: HashMap<usize, Message> = HashMap::new();
        for amend in self.brief_amends(&memo.branch)? {
            for (item, (index, sub, length)) in items.iter_mut().enumerate() {
                if matches!(
                    self.slots[*index].head.kind,
                    Kind::Message(Role::Assistant | Role::ToolResult | Role::System)
                ) {
                    continue;
                }
                let mut message = match amended.get(&item) {
                    Some(message) => message.clone(),
                    None => self.context_item(*index, *sub, bash_run_cap, &mut file)?,
                };
                if apply_brief_amend(std::slice::from_mut(&mut message), &amend) {
                    *length = message_json_len(&message);
                    amended.insert(item, message);
                    break;
                }
            }
        }

        let lengths: Vec<usize> = items.iter().map(|item| item.2).collect();
        let start = first(&lengths);
        let mut run = Vec::with_capacity(items.len() - start);
        for (item, &(index, sub, _)) in items.iter().enumerate().skip(start) {
            run.push(if let Some(message) = amended.remove(&item) {
                Item::Built(message)
            } else if let Some(&(result, reply)) = prunes.get(&item) {
                let mut message = self.context_item(index, sub, bash_run_cap, &mut file)?;
                apply_tool_result_prunes(std::slice::from_mut(&mut message), result, reply);
                Item::Built(message)
            } else {
                Item::Slot { index, sub }
            });
        }
        Ok(run)
    }
}
