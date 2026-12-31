use super::session::group_digits;
use super::transcript::{clock_hms, is_reply_row, output_text, settle_card, shown_text, text_rows};
use super::*;
#[path = "image_read.rs"]
mod image_read;
use image_read::success_body;
use frank_session::session::store::{read_header, transcript_paths};
use frank_session::session::store_caps::{COMPRESSED_SUFFIX, PLAIN_SUFFIX};
use frank_tui_chat::chat::note::note_card;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// What the id of a settled child's card opens with; the child's id follows.
const RESULT_CARD_ID: &str = "task-result:";

/// The most reports one poll reads, so a reopened session with many cards does not hold a frame.
const REPORTS_PER_POLL: usize = 4;

/// The most fork links a report lookup follows from a session.
const FORK_STEPS: usize = 8;

/// The directories whose children ledger may name a card's child: the session's own first, then one
/// per session it was forked from, nearest first.
type Ledgers = Rc<[PathBuf]>;

thread_local! {
    /// `ledgers` by session file: a written session never changes its parent.
    static LEDGERS: RefCell<HashMap<PathBuf, Ledgers>> = RefCell::default();

    /// The children whose report was not found, by ledger directory and child id, with the ledger's
    /// length at that read. The read is tried again only once the ledger has grown.
    static MISSED: RefCell<HashMap<(PathBuf, String), u64>> = RefCell::default();
}

/// A session file's name without its suffix, plain or compressed.
fn session_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    name.strip_suffix(COMPRESSED_SUFFIX)
        .or_else(|| name.strip_suffix(PLAIN_SUFFIX))
}

/// Where the ledgers of `session` and of the sessions it was forked from are. A parent is looked
/// for only beside the fork, under its exact id, so the lookup stays among this chat's forebears.
fn ledgers(session: &Path) -> Ledgers {
    if let Some(known) = LEDGERS.with_borrow(|ledgers| ledgers.get(session).cloned()) {
        return known;
    }
    let dir_of = |file: &Path| session_stem(file).map(|stem| file.with_file_name(stem));
    let mut chain: Vec<PathBuf> = dir_of(session).into_iter().collect();
    let mut at = session.to_path_buf();
    let mut header = read_header(session);
    // A header that does not read yet is read again at the next poll.
    let readable = header.is_some();
    for _ in 0..FORK_STEPS {
        let Some(fork) = header else { break };
        let Some((parent, beside)) = fork.parent_session.as_deref().zip(at.parent()) else {
            break;
        };
        let suffix = format!("_{parent}");
        let Some(file) = transcript_paths(beside)
            .into_iter()
            .find(|file| session_stem(file).is_some_and(|stem| stem.ends_with(&suffix)))
        else {
            break;
        };
        if let Some(dir) = dir_of(&file) {
            chain.push(dir);
        }
        header = read_header(&file);
        at = file;
    }
    let chain: Ledgers = chain.into();
    if readable {
        LEDGERS.with_borrow_mut(|ledgers| ledgers.insert(session.to_path_buf(), chain.clone()));
    }
    chain
}

/// The cards that still show the pointer to a report not looked for yet.
struct UnreadReports {
    ledgers: Ledgers,
    /// The bytes the ledgers hold together.
    ledger_len: u64,
    /// Each card's row and the bytes its pointer names, newest first.
    cards: Vec<(usize, usize)>,
}

/// `key: value` pairs in object order. A string keeps its first line, cut to 80 characters (a header
/// display width; the card's width cut in tool_card.rs does the final fit). An object or array shows
/// its size, `{…N keys}` or `[…N items]`; numbers, bools and null are JSON.
pub(super) fn compact(args: &JsonObject) -> String {
    args.iter()
        .map(|(key, value)| {
            let value = match value {
                Value::Object(map) => format!("{{…{} keys}}", map.len()),
                Value::Array(items) => format!("[…{} items]", items.len()),
                Value::String(text) => match text.lines().next().unwrap_or_default() {
                    line if line.chars().count() > 80 => {
                        format!("{}…", line.chars().take(79).collect::<String>())
                    }
                    line => line.to_owned(),
                },
                other => other.to_string(),
            };
            format!("{key}: {value}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The title of a lane tool's call, from the hook its registry entry carries. `card_dispatch` knows
/// only the base tools' entries.
fn lane_title(name: &str, args: &JsonObject) -> Option<String> {
    use frank_tools_lanes::tools::{ask, hub, task};
    match name {
        _ if name == ask::NAME.as_str() => ask::card_args(args),
        _ if name == hub::NAME.as_str() => hub_title(args),
        _ if name == task::NAME.as_str() => {
            amend_title(args).or_else(|| task::card::card_args(args))
        }
        _ => None,
    }
}

/// `hub::card_args`, then for a send the first line of its message, which no other part of the card
/// shows. The header's width cut does the fit.
fn hub_title(args: &JsonObject) -> Option<String> {
    let title = frank_tools_lanes::tools::hub::card_args(args)?;
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .filter(|_| args.get("op").and_then(Value::as_str) == Some("send"))
        .and_then(frank_fmt::text::first_nonblank_line);
    Some(match message {
        Some(message) => format!("{title}: {message}"),
        None => title,
    })
}

/// `amend <child id> <section heading>` for a `task` call that edits a running child's brief. The tool
/// reads `amend` before `tasks` and `wait`, and takes one with a blank id as absent; so does this.
fn amend_title(args: &JsonObject) -> Option<String> {
    let amend = args.get("amend")?;
    let id = amend
        .get("id")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?;
    Some(match amend.get("section").and_then(Value::as_str) {
        Some(section) if !section.trim().is_empty() => format!("amend {id} {section}"),
        _ => format!("amend {id}"),
    })
}

/// One tool call this chat has seen start, whose result it has not applied yet. The call's id finds its card.
/// `claimed` says its execution has taken over the card its stream drew. The entry goes when the call's result
/// lands, or when the turn ends without one, so a call cut off before its result keeps its entry for the events
/// that still come.
#[derive(Debug)]
pub(super) struct StreamedCall {
    /// The index its start named. `None` for a call the chat first saw execute, which has no stream.
    pub(super) content_index: Option<usize>,
    /// The call's id from its start, or empty when the start named none (its card is keyed by its
    /// content index until execution).
    pub(super) id: String,
    /// The tool's name from its start, or empty when the start named none.
    pub(super) name: String,
    pub(super) args: String,
    pub(super) claimed: bool,
    /// Whether a cut ended the reply while this call's arguments streamed, so deltas the cut lost are not in `args`.
    pub(super) cut: bool,
}

impl StreamedCall {
    /// The card this call draws under: its id, or `tool-stream:N` by its content index for a
    /// start that named none, which the call's execution re-keys to its id.
    pub(super) fn card_key(&self) -> String {
        card_key(&self.id, self.content_index.unwrap_or_default())
    }
}

/// `StreamedCall::card_key` for a call known by its id and content index alone.
pub(super) fn card_key(id: &str, content_index: usize) -> String {
    match id.is_empty() {
        true => format!("tool-stream:{content_index}"),
        false => id.to_owned(),
    }
}

/// The text of the result a cancelled run gives a call it cut short.
pub(super) const ABORTED_TEXT: &str = "Operation aborted";

/// The header note of a call whose arguments are still streaming: the bytes received so far and, for
/// a `task` call, its `name` value once the arguments show it whole.
pub(super) fn stream_note(name: &str, args: &str) -> String {
    let bytes = format!("writing… {} bytes", group_digits(args.len() as u64));
    match partial_name(args) {
        Some(value) if name == frank_tools_lanes::tools::task::NAME.as_str() => {
            format!("{bytes}{NOTE_SEPARATOR}{value}")
        }
        _ => bytes,
    }
}

/// What the arguments received so far draw for a call named `name`: the pending card's header note
/// and, once they show the call is a `task`, `edit` or `write` call, that tool and its body.
pub(super) fn streamed_draw(
    name: &str,
    args: &str,
    look: &chat_theme::Look,
) -> (String, Option<(&'static str, CardBody)>) {
    let preview = frank_tools_lanes::tools::stream_preview::streaming_body(args, look)
        .map(|preview| (preview.tool, painter_body(preview.body)));
    (stream_note(name, args), preview)
}

/// The pending card of a call whose arguments are streaming, drawn now.
pub(super) fn streamed_card(id: String, name: String, note: String, body: CardBody) -> ToolCard {
    ToolCard {
        id,
        name,
        args: String::new(),
        note,
        status: ToolStatus::Pending,
        started: Some(std::time::Instant::now()),
        body,
    }
}

/// The value of the first `"name"` key in streamed JSON `args`, once its closing quote has arrived.
/// A value with an escape is not shown, since its text is not yet whole.
fn partial_name(args: &str) -> Option<&str> {
    const KEY: &str = "\"name\"";
    let after_key = &args[args.find(KEY)? + KEY.len()..];
    let value = after_key
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    let name = &value[..value.find('"')?];
    (!name.contains('\\')).then_some(name)
}

/// A card for a call that has not finished. Its header is the call's arguments, as the live start
/// event shows them. A pending `ask` card says which keys answer it, since its picker is drawn
/// outside the transcript.
pub(super) fn tool_card(
    id: String,
    name: String,
    args: &JsonObject,
    look: &chat_theme::Look,
) -> ToolCard {
    let note = frank_tool_api::card::call_note(&name, args).unwrap_or_default();
    let body = if frank_tools_lanes::tools::ask::is_ask_call(&name, args) {
        CardBody::Text(look.ask_help.clone())
    } else {
        CardBody::Text(String::new())
    };
    // `card_dispatch` also returns `None` for a tool outside its registry that has a summary.
    let args = frank_tools::card_dispatch::card_args(&name, args)
        .or_else(|| lane_title(&name, args))
        .or_else(|| match name.as_str() {
            // These two summaries leave out arguments the compact form shows.
            "lsp" | "memory" => None,
            _ => frank_tool_api::card::summary(&name, args),
        })
        .unwrap_or_else(|| compact(args));
    ToolCard {
        id,
        name,
        args,
        note,
        status: ToolStatus::Pending,
        started: None,
        body,
    }
}

/// The part of a delivery's header the cards do not already say: a BLOCKED report's line, without
/// the sentence that instructs the model. `None` for a header that only reports completion.
fn result_lead(header: &str) -> Option<&str> {
    header.starts_with("BLOCKED").then(|| {
        header
            .strip_suffix(" Resume your work using the results below.")
            .unwrap_or(header)
    })
}

/// A delivered child batch as the transcript draws it: a BLOCKED line when the batch has one, then
/// one message card per job. The model reads the envelope; a card carries the same status, child,
/// duration and result text. A `<mail-pointers>` record draws its pointer rows instead. `None` for
/// any other text.
pub(super) fn result_entries(
    text: &str,
    time: &str,
    look: &chat_theme::Look,
) -> Option<Vec<Entry>> {
    if let Some(pointers) = hub_view::pointers(text) {
        return Some(vec![pointers]);
    }
    let delivery = Delivery::parse(text)?;
    let mut rows = Vec::with_capacity(delivery.cards.len() + 1);
    if let Some(lead) = delivery.notice.as_deref().and_then(result_lead) {
        rows.push(Entry::Note(note_card("Results", lead)));
    }
    rows.extend(delivery.cards.into_iter().map(|card| {
        let failed = (!card.succeeded()).then(|| Badge {
            word: card.status_word(look).to_owned(),
            failed: true,
        });
        hub_view::message(
            format!("{RESULT_CARD_ID}{}", card.id),
            card.heading(look),
            time.to_owned(),
            &card.detail(),
            hub_view::Tail::Result(failed),
            look,
        )
    }));
    Some(rows)
}

/// Joins the parts of a card's header note.
pub(super) const NOTE_SEPARATOR: &str = " · ";

/// How a finished tool call settles its card.
pub(super) struct Outcome {
    pub(super) status: ToolStatus,
    pub(super) body: CardBody,
    /// The result's part of the header note, such as `exit 1 · 20s`.
    pub(super) note: Option<String>,
    /// The settled header that replaces the args the card started with. `None` keeps them.
    pub(super) header: Option<String>,
}

/// The status, card body, header note and settled header of a finished tool result. The error
/// flag decides the status; the tool's own card body wins over the plain text of the result. A
/// `read` of an image carries the image's facts from `details.image`, and names `model` on the
/// not-sent row when the result says the image was not attached.
pub(super) fn tool_outcome(
    tool_name: &str,
    result: &ToolResultMessage,
    look: &chat_theme::Look,
    model: &str,
) -> Outcome {
    let text = output_text(&result.content);
    let note = frank_tool_api::card::result_note(
        tool_name,
        result.details.as_ref(),
        &text,
        result.duration_ms,
    );
    let header = frank_tools::card_dispatch::card_header(tool_name, result.details.as_ref());
    if result.is_error
        && tool_name == frank_tools_lanes::tools::ask::NAME.as_str()
        && text == ABORTED_TEXT
    {
        return Outcome {
            status: ToolStatus::Cancelled,
            body: CardBody::Text(look.tool_cancelled_text.clone()),
            note,
            header,
        };
    }
    if result.is_error {
        // An error can carry outside text in an untrusted block. Bash output is shown as it is,
        // since a command may print a file that holds the tag.
        let body = if tool_name == frank_tools::bash::NAME.as_str() {
            match frank_tool_api::card::split_bash_failure(&text) {
                Some((output, error)) => CardBody::Failure { output, error },
                None => CardBody::Text(text),
            }
        } else {
            CardBody::Text(shown_text(&result.content))
        };
        return Outcome {
            status: ToolStatus::Failed,
            body,
            note,
            header,
        };
    }
    if frank_tools_lanes::tools::ask::open_ask_details(result.details.as_ref(), &result.tool_call_id)
        .is_some()
    {
        return Outcome {
            status: ToolStatus::Pending,
            body: CardBody::Text(look.ask_help.clone()),
            note,
            header,
        };
    }
    if tool_name == frank_tools_lanes::tools::task::NAME.as_str()
        && let Some(details) = result.details.as_ref()
    {
        if let Some(body) = card::card_body(Some(details), look) {
            let lost = !launch_errors(details).is_empty();
            // The lane rows carry a child until it settles, so a card whose children still run is
            // not done: its progress updates keep it, and the one that ends the last child settles it.
            // A lost child the results still read as running (its session row was never stored) ends
            // the card here, so no update draws it as running again.
            let status = if card::has_running(Some(details))
                && (!lost || card::has_unlaunched(Some(details)))
            {
                ToolStatus::Pending
            } else if lost {
                ToolStatus::Failed
            } else {
                ToolStatus::Ok
            };
            return Outcome {
                status,
                body: painter_body(body),
                note,
                header,
            };
        }
    }
    let body = success_body(tool_name, result, text, model);
    Outcome {
        status: ToolStatus::Ok,
        body,
        note,
        header,
    }
}

/// The painter's card body for the body a tool produced: a `todo` body becomes one row per phase
/// heading and task.
pub fn painter_body(body: frank_tool_api::api::CardBody) -> CardBody {
    match body {
        frank_tool_api::api::CardBody::Text(text) => CardBody::Text(text),
        frank_tool_api::api::CardBody::Matches { text, needle } => {
            CardBody::Matches { text, needle }
        }
        frank_tool_api::api::CardBody::Diff(diff) => CardBody::Diff(diff),
        frank_tool_api::api::CardBody::Lanes(rows) => CardBody::Lanes(
            rows.into_iter()
                .map(|row| frank_tui_chat::chat::LaneRow {
                    status: match row.status {
                        frank_tool_api::api::LaneStatus::Running => {
                            frank_tui_chat::chat::LaneStatus::Running
                        }
                        frank_tool_api::api::LaneStatus::Done => {
                            frank_tui_chat::chat::LaneStatus::Done
                        }
                        frank_tool_api::api::LaneStatus::Failed => {
                            frank_tui_chat::chat::LaneStatus::Failed
                        }
                        frank_tool_api::api::LaneStatus::Cancelled => {
                            frank_tui_chat::chat::LaneStatus::Cancelled
                        }
                    },
                    elapsed_ms: row.elapsed_ms,
                    name: row.name,
                    lead: row.lead,
                    brief: row.brief,
                    hint: row.hint,
                    tail: Vec::new(),
                    id: row.id,
                })
                .collect(),
        ),
        frank_tool_api::api::CardBody::Todo(phases) => CardBody::Todo(
            phases
                .iter()
                .flat_map(|phase| {
                    let mut rows = Vec::with_capacity(phase.tasks.len() + 1);
                    rows.push(TodoRow::Phase(phase.name.clone()));
                    rows.extend(phase.tasks.iter().map(|task| TodoRow::Task {
                        status: todo_status(task.status),
                        text: task.content.clone(),
                        blocker: task.blocker.clone(),
                    }));
                    rows
                })
                .collect(),
        ),
    }
}

/// The painter's status for the status a `todo` task carries.
pub(super) fn todo_status(status: frank_tool_api::todo::TodoStatus) -> TodoStatus {
    match status {
        frank_tool_api::todo::TodoStatus::Pending => TodoStatus::Pending,
        frank_tool_api::todo::TodoStatus::InProgress => TodoStatus::InProgress,
        frank_tool_api::todo::TodoStatus::Completed => TodoStatus::Done,
        frank_tool_api::todo::TodoStatus::Abandoned => TodoStatus::Abandoned,
        frank_tool_api::todo::TodoStatus::Blocked => TodoStatus::Blocked,
    }
}

impl ChatState {
    /// Reveals streamed text through `buffer` at its paced rate from now on.
    pub fn pace_stream(&mut self, buffer: StreamBuffer) {
        self.stream = Some(buffer);
    }

    /// Moves one frame of the paced reveal into the transcript, then every held event the reveal
    /// has caught up with. The frame tick calls it. Returns whether the transcript changed.
    pub fn stream_frame(&mut self) -> bool {
        let Some(buffer) = self.stream.as_mut() else {
            return false;
        };
        let ops = buffer.flush_smooth_frame();
        let mut changed = !ops.is_empty();
        self.apply_ops(ops);
        // Held streamed text joins the buffer at once, so the reveal paces the whole backlog.
        // A tool-call delta and any other event wait until the text before them is shown.
        while let Some(event) = self.held.pop_front() {
            let waits = !matches!(event, AgentEvent::MessageUpdate { .. });
            if waits && !self.stream.as_ref().is_none_or(StreamBuffer::is_empty) {
                self.held.push_front(event);
                break;
            }
            changed = true;
            self.enqueue(event);
        }
        changed
    }

    /// Whether `event` is news the chat draws while its call runs rather than behind the paced
    /// reveal. A tool call's start and argument deltas place at once, so its card shows and its
    /// byte count grows while the arguments stream. The text that arrived before such an event is
    /// shown first, so the card still lands after that text. Returns whether the caller places the
    /// event now.
    pub(super) fn tool_news(&mut self, event: &AgentEvent) -> bool {
        if !matches!(
            event,
            AgentEvent::MessageUpdate {
                event:
                    AssistantMessageEvent::ToolcallStart { .. }
                        | AssistantMessageEvent::ToolcallDelta { .. },
            }
            | AgentEvent::ToolExecutionStart { .. }
            | AgentEvent::ToolExecutionUpdate { .. }
                | AgentEvent::ToolExecutionEnd { .. }
        ) {
            return false;
        }
        self.flush_stream();
        true
    }

    /// Whether the paced reveal has shown everything it was given.
    pub fn stream_idle(&self) -> bool {
        self.held.is_empty() && self.stream.as_ref().is_none_or(StreamBuffer::is_empty)
    }

    /// Shows everything the paced reveal still holds, in order. Every row the chat adds itself
    /// runs this first, so it lands after the text and events that arrived before it.
    pub fn flush_stream(&mut self) {
        let Some(buffer) = self.stream.as_mut() else {
            return;
        };
        let ops = buffer.flush();
        self.apply_ops(ops);
        for event in std::mem::take(&mut self.held) {
            self.place(event);
        }
    }

    /// Drops what the paced reveal holds: the transcript is being replaced.
    pub(super) fn drop_stream(&mut self) {
        if let Some(buffer) = self.stream.as_mut() {
            buffer.clear();
        }
        self.held.clear();
        self.blank_text.clear();
        self.blank_thinking.clear();
        self.drop_run();
    }

    /// Forgets the open reply's text run, whose rows left the transcript. A reply that has sent text
    /// is no longer whole here, so under an open round the rest of its text waits for its end.
    pub(super) fn drop_run(&mut self) {
        self.run_raw.clear();
        self.reply_whole &= !self.text_streaming && self.stream_idle();
    }

    /// Writes one chunk of a streaming call's arguments into its buffer, and refreshes the pending
    /// card's note with the bytes received. The card's body follows once the arguments show the call
    /// is a `task`, `edit` or `write` call; a start that named no tool draws its card only then, since
    /// the stream names no tool and the tool is recognised from the argument keys only it writes.
    pub(super) fn stream_call(&mut self, content_index: usize, delta: &str) {
        let Some(at) = self
            .streamed
            .iter()
            .rposition(|call| call.content_index == Some(content_index))
        else {
            return;
        };
        let call = &mut self.streamed[at];
        call.args.push_str(delta);
        let id = call.card_key();
        let (note, preview) = streamed_draw(&call.name, &call.args, &self.texts);
        if let Some(index) = self.pending_card(&id)
            && let Entry::Tool(card) = &mut self.entries[index]
        {
            card.note = note;
            if let Some((_, body)) = preview {
                card.body = body;
            }
            self.touch_row(index);
        } else if let Some((tool, body)) = preview {
            self.run_raw.clear();
            self.push_row(Entry::Tool(streamed_card(id, tool.to_owned(), note, body)));
            self.sync_running_fx();
        }
    }

    /// Draws the pending card of a call whose start named its tool, so the call shows while its
    /// arguments stream. Its execution takes the card over by its key (`adopt_streamed`).
    pub(super) fn open_streamed_card(&mut self, call: &StreamedCall) {
        self.run_raw.clear();
        self.push_row(Entry::Tool(streamed_card(
            call.card_key(),
            call.name.clone(),
            stream_note(&call.name, &call.args),
            CardBody::Text(String::new()),
        )));
        self.sync_running_fx();
    }

    /// Whether a call of this id is in the transcript or in flight. A provider that reuses an id gets no streamed
    /// card for the repeat: its card is drawn at execution.
    pub(super) fn call_id_known(&self, id: &str) -> bool {
        self.streamed.iter().any(|call| call.id == id)
            || self
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Tool(card) if card.id == id))
    }

    /// The row of the newest pending card under `id`.
    fn pending_card(&self, id: &str) -> Option<usize> {
        self.entries.iter().rposition(|entry| {
            matches!(entry, Entry::Tool(card) if card.id == id && card.status == ToolStatus::Pending)
        })
    }

    /// Draws the card of a call that starts executing. The card its stream drew under the call's id, or
    /// under `tool-stream:N` when its start named no id, is taken over once, and so is the card of a call a
    /// resumed turn runs again (`adopt_rerun`). A call without one, or a call whose card is already taken,
    /// draws its own card as master does.
    pub(super) fn start_call(&mut self, id: &str, name: &str, args: &JsonObject) {
        // A start that named no id is matched by the arguments the call executes with; its card is keyed by its content index
        // (`StreamedCall::card_key`) until this re-keys it to the call's id.
        let unclaimed = self
            .streamed
            .iter()
            .position(|call| {
                !call.claimed
                    && match call.id.is_empty() {
                        // A zero-argument call streams no argument text, and its executed arguments are `{}`.
                        true => match call.args.trim() {
                            "" => args.is_empty(),
                            raw => serde_json::from_str::<JsonObject>(raw)
                                .is_ok_and(|streamed| &streamed == args),
                        },
                        false => call.id == id,
                    }
            })
            .or_else(|| self.cut_call_named(name));
        let adopted = match unclaimed {
            Some(at) => {
                let key = self.streamed[at].card_key();
                self.streamed[at].claimed = true;
                let adopted = self.adopt_streamed(id, &key, name, args);
                if adopted && self.streamed[at].id.is_empty() {
                    self.streamed.remove(at);
                }
                adopted
            }
            None => self.adopt_rerun(id, name, args),
        };
        if !adopted {
            self.run_raw.clear();
            let mut card = tool_card(id.to_owned(), name.to_owned(), args, &self.texts);
            card.started = Some(std::time::Instant::now());
            self.push_row(Entry::Tool(card));
        }
        if !self.streamed.iter().any(|call| call.id == id) {
            self.streamed.push(StreamedCall {
                content_index: None,
                id: id.to_owned(),
                name: name.to_owned(),
                args: String::new(),
                claimed: true,
                cut: false,
            });
        }
        self.sync_running_fx();
    }

    /// Takes over the card of a call that a daemon restart cut and the resumed turn runs again under its id, and
    /// says whether there was one. That card shows the same call, below the last user message. It is pending, or
    /// cancelled when the rejoin came before the daemon had started the resumed turn. `false` for an id whose
    /// call this connection saw start and still holds: a provider that reuses an id gets a card per call.
    /// A card that already has a clock ran live and is never taken over.
    fn adopt_rerun(&mut self, id: &str, name: &str, args: &JsonObject) -> bool {
        if self.streamed.iter().any(|call| call.id == id && !call.cut) {
            return false;
        }
        let built = tool_card(id.to_owned(), name.to_owned(), args, &self.texts);
        let card_at = self
            .entries
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, entry)| !matches!(entry, Entry::User { .. }))
            .find(|(_, entry)| {
                matches!(entry, Entry::Tool(card) if card.id == id
                    && card.name == built.name
                    && card.args == built.args
                    && matches!(card.status, ToolStatus::Pending | ToolStatus::Cancelled)
                    && card.started.is_none())
            })
            .map(|(index, _)| index);
        let Some(index) = card_at else {
            return false;
        };
        if let Entry::Tool(card) = &mut self.entries[index] {
            if card.status == ToolStatus::Cancelled {
                card.status = ToolStatus::Pending;
                card.body = built.body;
            }
            // A card drawn from the history has no clock until its call runs.
            card.started.get_or_insert_with(std::time::Instant::now);
        }
        self.touch_tool(id);
        true
    }

    /// The first call a cut left without its arguments, whose pending card under its content index is a card of tool
    /// `name`. A cut can lose the deltas after a no-id call's streamed prefix, so the prefix no longer equals the
    /// executed arguments; the call's card is then taken by its tool name.
    fn cut_call_named(&self, name: &str) -> Option<usize> {
        self.streamed.iter().position(|call| {
            call.cut
                && call.id.is_empty()
                && !call.claimed
                && matches!(self.pending_card(&call.card_key()), Some(index)
                    if matches!(&self.entries[index], Entry::Tool(card) if card.name == name))
        })
    }

    /// Applies a call's result to its card and forgets the call, so a result lands once.
    pub(super) fn finish_call(&mut self, id: &str, outcome: Outcome) {
        self.streamed.retain(|call| call.id != id);
        self.finish_tool(id, outcome);
    }

    /// Cancels the pending card under `id`, which its call's turn ended without a result.
    pub(super) fn cancel_card(&mut self, id: &str) {
        if let Some(index) = self.pending_card(id)
            && let Entry::Tool(card) = &mut self.entries[index]
        {
            card.status = ToolStatus::Cancelled;
            card.body = CardBody::Text(self.texts.tool_cancelled_text.clone());
            self.touch_row(index);
        }
    }

    /// Whether the pending card under `card_key`, the key its stream drew, is there. When it is, the card takes the
    /// call's id, name, header and note in place, and its body too when the streamed preview was another tool's, so
    /// the transcript keeps one card for one call.
    fn adopt_streamed(
        &mut self,
        tool_call_id: &str,
        card_key: &str,
        tool_name: &str,
        args: &JsonObject,
    ) -> bool {
        let Some(index) = self.pending_card(card_key) else {
            return false;
        };
        let built = tool_card(
            tool_call_id.to_owned(),
            tool_name.to_owned(),
            args,
            &self.texts,
        );
        if let Entry::Tool(card) = &mut self.entries[index] {
            card.id = tool_call_id.to_owned();
            // The card keeps the body its stream drew, unless the tool differs or the call has a body.
            if card.name != tool_name
                || matches!(&built.body, CardBody::Text(text) if !text.is_empty())
            {
                card.body = built.body;
            }
            card.name = tool_name.to_owned();
            card.args = built.args;
            card.note = built.note;
        }
        self.touch_tool(tool_call_id);
        true
    }

    /// Cancels the cards of the calls still in flight: their turn ended, or a reply that never got to run them
    /// was cut off, so a card left pending does not spin on.
    pub(super) fn settle_streamed(&mut self) {
        for call in std::mem::take(&mut self.streamed) {
            self.cancel_card(&call.card_key());
        }
        if !self
            .entries
            .iter()
            .any(|entry| matches!(entry, Entry::Tool(card) if card.status == ToolStatus::Pending))
        {
            self.sidebar.fx_stop(FxSurface::ToolRunning);
        }
    }

    /// Keeps a live `task` card current from one progress update: its lane rows, and its own status
    /// once the last child has settled. Returns whether a card it found changed.
    pub(super) fn refresh_live_card(
        &mut self,
        tool_call_id: &str,
        details: Option<&Value>,
        content: &[UserContent],
    ) -> bool {
        if frank_tools_lanes::tools::task::tail::transcript_list(details).is_some() {
            self.sync_task_tails(tool_call_id, details);
            return false;
        }
        let transcripts = self.tails.paths(tool_call_id);
        let live = card::live_body(details, &self.texts, &transcripts);
        let running = card::has_running(details);
        let changed = {
            let Some(Entry::Tool(card)) = self
                .entries
                .iter_mut()
                .rev()
                .find(|entry| matches!(entry, Entry::Tool(card) if card.id == tool_call_id))
            else {
                return false;
            };
            match live {
                Some(body) if card.status == ToolStatus::Pending => {
                    let mut body = painter_body(body);
                    if let (CardBody::Lanes(rows), CardBody::Lanes(old)) = (&mut body, &card.body) {
                        // A progress update carries no brief text, so the card keeps the brief it already drew.
                        for row in rows
                            .iter_mut()
                            .filter(|row| row.brief.is_empty() && row.hint.is_none())
                        {
                            if let Some(prev) = old.iter().find(|prev| prev.id == row.id) {
                                row.brief = prev.brief.clone();
                                row.hint = prev.hint.clone();
                            }
                        }
                    }
                    card.body = body;
                    if !running {
                        card.status = if card::has_unlaunched(details) {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Ok
                        };
                    }
                    true
                }
                Some(_) => false,
                None if card.status == ToolStatus::Pending => {
                    card.body = CardBody::Text(output_text(content));
                    true
                }
                None => false,
            }
        };
        if changed {
            self.touch_tool(tool_call_id);
        }
        changed
    }

    /// Whether the newest card of call `id` is still pending: a live tail belongs to a pending card only.
    pub(super) fn task_card_pending(&self, id: &str) -> bool {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                Entry::Tool(card) if card.id == id => Some(card.status == ToolStatus::Pending),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Copies the tail lines of call `id`'s children into the lane rows of its newest card. Returns
    /// whether a row's lines changed.
    pub(super) fn draw_tails(&mut self, id: &str) -> bool {
        let changed = {
            let Some(Entry::Tool(card)) = self
                .entries
                .iter_mut()
                .rev()
                .find(|entry| matches!(entry, Entry::Tool(card) if card.id == id))
            else {
                return false;
            };
            let CardBody::Lanes(rows) = &mut card.body else {
                return false;
            };
            let mut changed = false;
            for (index, row) in rows.iter_mut().enumerate() {
                let lines = self.tails.lines(id, index);
                if row.tail != lines {
                    row.tail = lines;
                    changed = true;
                }
            }
            changed
        };
        if changed {
            self.touch_tool(id);
        }
        changed
    }

    /// Re-applies the child tails of call `id` after its lane rows were rebuilt from `details`. A
    /// card that is no longer pending drops its tails.
    pub(super) fn sync_task_tails(&mut self, id: &str, details: Option<&Value>) {
        if self.task_card_pending(id) {
            self.tails.note(
                id,
                frank_tools_lanes::tools::task::tail::running_transcripts(details),
            );
            self.draw_tails(id);
        } else {
            self.tails.forget(id);
        }
    }

    /// Whether a running `task` card has a child transcript to tail, or a result card a report to
    /// read, which the idle loop polls for.
    pub fn task_tails_live(&self) -> bool {
        self.tails.is_live() || self.unread_reports().is_some()
    }

    /// Names the session the chat shows: its session file, `None` when that is no file on this
    /// machine. A move to another session with no redraw (`/attach`) leaves the drawn rows behind,
    /// and their cards keep the pointer.
    pub fn show_session(&mut self, file: Option<&Path>) {
        let shown = self.report_session.as_ref().map(Option::as_deref);
        if shown == Some(file) {
            return;
        }
        if shown.is_some() {
            self.report_floor = Rows::alloc_rev();
        }
        self.report_session = Some(file.map(Path::to_owned));
    }

    /// The result cards whose report `fill_reports` has yet to look for. Only the newest card of a
    /// child counts: a revived child's session file no longer ends on its earlier report.
    fn unread_reports(&self) -> Option<UnreadReports> {
        // The open child's cards are for its own children, so the ledger is beside its session.
        let (session, floor) = match self.read_only_path() {
            Some(child) => (child, 0),
            None => (self.report_session.as_ref()?.as_deref()?, self.report_floor),
        };
        let mut seen = HashSet::new();
        let mut cards = Vec::new();
        let drawn = self.drawn_entries().iter().zip(self.entry_revs());
        for (row, (entry, rev)) in drawn.enumerate().rev() {
            if let Entry::Message(message) = entry
                && *rev > floor
                && let Some(id) = message.id.strip_prefix(RESULT_CARD_ID)
                && seen.insert(id)
                && let Some(bytes) = card::pointed_bytes(id, &message.body)
            {
                cards.push((row, bytes, id));
            }
        }
        if cards.is_empty() {
            return None;
        }
        let ledgers = ledgers(session);
        let ledger_len: u64 = ledgers
            .iter()
            .filter_map(|dir| {
                std::fs::metadata(dir.join(frank_archive::child_ledger::FILE_NAME)).ok()
            })
            .map(|meta| meta.len())
            .sum();
        if ledger_len == 0 {
            return None;
        }
        let dir = ledgers.first()?;
        let cards: Vec<(usize, usize)> = MISSED.with_borrow(|missed| {
            cards
                .into_iter()
                .filter(|(_, _, id)| {
                    missed.get(&(dir.clone(), (*id).to_owned())) != Some(&ledger_len)
                })
                .map(|(row, bytes, _)| (row, bytes))
                .collect()
        });
        (!cards.is_empty()).then_some(UnreadReports {
            ledgers,
            ledger_len,
            cards,
        })
    }

    /// Puts the child's own report in the result cards that hold only the pointer to it. The report
    /// goes to the screen alone: the session and the model keep the pointer. A card whose report is
    /// not found keeps the pointer too. Returns whether a card changed.
    fn fill_reports(&mut self) -> bool {
        let Some(unread) = self.unread_reports() else {
            return false;
        };
        let ledgers: Vec<_> = unread
            .ledgers
            .iter()
            .map(|dir| frank_archive::child_ledger::read(dir))
            .collect();
        let mut changed = false;
        for (row, bytes) in unread.cards.into_iter().take(REPORTS_PER_POLL) {
            let Entry::Message(message) = &self.drawn_entries()[row] else {
                continue;
            };
            let id = message
                .id
                .strip_prefix(RESULT_CARD_ID)
                .unwrap_or(&message.id);
            // The nearest ledger that names the child is the one its card came from.
            let report = ledgers
                .iter()
                .find_map(|entries| entries.iter().find(|entry| entry.id == id))
                .and_then(|entry| card::delivered_report(entry, bytes));
            let Some(report) = report else {
                let key = (unread.ledgers[0].clone(), id.to_owned());
                MISSED.with_borrow_mut(|missed| missed.insert(key, unread.ledger_len));
                continue;
            };
            let filled = hub_view::message(
                message.id.clone(),
                message.head.clone(),
                message.time.clone(),
                &report,
                hub_view::Tail::Result(message.badge.clone()),
                &self.texts,
            );
            if self.readonly.is_some() {
                self.put_child_row(row, filled);
            } else {
                self.entries[row] = filled;
                self.touch_row(row);
            }
            changed = true;
        }
        changed
    }

    /// Fills the result cards that wait for their report, then reads what each running child's
    /// transcript gained and redraws the cards whose lines moved. Returns whether a card's rows
    /// changed. A `max_bytes` of `0` turns the live block off.
    pub fn poll_task_tails(&mut self, max_bytes: u64) -> bool {
        let filled = self.fill_reports();
        if max_bytes == 0 || !self.tails.is_live() {
            return filled;
        }
        for id in self.tails.calls() {
            if !self.task_card_pending(&id) {
                self.tails.forget(&id);
            }
        }
        let keep = self.texts.collapsed_body_lines;
        let changed = self.tails.poll(max_bytes, keep, &self.texts);
        let mut drawn = filled;
        for id in &changed {
            drawn |= self.draw_tails(id);
        }
        drawn
    }

    /// `Rosters::record` for a live event. A child that settles in it starts `childFinished` on the
    /// newest row, and the return says that a child settled. Replay goes through `seed_rosters`,
    /// which stays silent.
    pub(super) fn record_live_roster(
        &mut self,
        tool_name: &str,
        is_error: bool,
        details: Option<&Value>,
    ) -> bool {
        let settled = |rows: &[ChildResult]| {
            rows.iter()
                .filter(|child| !matches!(child.status, ChildStatus::Running))
                .count()
        };
        let before = settled(&self.rosters.subagents);
        self.rosters.record(tool_name, is_error, details);
        let finished = settled(&self.rosters.subagents) > before;
        if finished {
            self.fx_on_newest(FxSurface::ChildFinished);
        }
        finished
    }

    /// Counts streamed content for the side panel's live decode rate and the busy row's live figures.
    /// The first content of a reply opens the stream window.
    pub(super) fn note_content(&mut self, chars: usize) {
        let opens = self.first_content.is_none();
        self.first_content.get_or_insert_with(Instant::now);
        self.streamed_chars += chars as u64;
        self.count_live(chars as u64, opens);
    }

    /// Extends the last entry while it is still streaming text; otherwise starts a new entry, so
    /// an entry is never reopened after another one came after it. Whitespace alone opens no entry.
    /// The text goes through `append_run_text`, so a hand-over block never shows raw. A reply this chat
    /// has only part of cannot be read for one: outside a round it streams as it arrives.
    pub(super) fn append_text(&mut self, delta: &str) {
        if self.reply_whole || self.round.open() {
            self.append_run_text(delta);
            return;
        }
        if let Some(Entry::Assistant {
            text,
            streaming: true,
            ..
        }) = self.last_row_mut()
        {
            text.push_str(delta);
            return;
        }
        self.close_thinking();
        if delta.trim().is_empty() {
            self.blank_text.push_str(delta);
            return;
        }
        let mut text = std::mem::take(&mut self.blank_text);
        text.push_str(delta);
        let time = self
            .reply_time
            .clone()
            .unwrap_or_else(|| clock_hms(self.zone));
        self.push_row(Entry::Assistant {
            text,
            streaming: true,
            time: Some(time),
            interrupted: false,
        });
    }

    /// `append_text` for a run that may hold a hand-over. The text joins the run's raw text, and the run's rows are
    /// drawn from `handover::pieces` of that text, so a hand-over block shows as its line and its raw
    /// text never reaches the rows, while the paced reveal and the rows drawn so far are rebuilt from it.
    /// A run with no backtick yet keeps its plain streaming row, which is the same text. A reply this
    /// chat has only part of draws no text here: `show_unstreamed` draws all of it when it ends.
    fn append_run_text(&mut self, delta: &str) {
        if !self.reply_whole {
            self.close_thinking();
            // While none of the reply's rows is drawn, the reply starts below the rows drawn since
            // the chat joined it.
            let from = self.reply_from.min(self.entries.len());
            if !self.entries[from..].iter().any(is_reply_row) {
                self.reply_from = self.entries.len();
            }
            return;
        }
        if self.run_raw.is_empty() {
            self.close_thinking();
            if delta.trim().is_empty() {
                self.blank_text.push_str(delta);
                return;
            }
            self.run_raw = std::mem::take(&mut self.blank_text);
            self.run_from = self.entries.len();
            self.run_fenced = false;
        }
        self.run_raw.push_str(delta);
        self.run_fenced |= delta.contains('`');
        if !self.run_fenced
            && self.run_from < self.entries.len()
            && let Some(Entry::Assistant {
                text,
                streaming: true,
                ..
            }) = self.last_row_mut()
        {
            text.push_str(delta);
            return;
        }
        self.redraw_run();
    }

    /// Replaces the open text run's rows with the rows `run_raw` draws as, at the end of the
    /// transcript. A row that landed inside the run, such as a notice, stays above them.
    fn redraw_run(&mut self) {
        let time = self
            .reply_time
            .clone()
            .unwrap_or_else(|| clock_hms(self.zone));
        let rows = text_rows(&self.run_raw, true, &time);
        // Only the streaming text grew: its row is extended where it stands.
        if let [Entry::Assistant { text: grown, .. }] = rows.as_slice()
            && self.run_from + 1 == self.entries.len()
            && let Some(Entry::Assistant {
                text,
                streaming: true,
                ..
            }) = self.last_row_mut()
            && let Some(added) = grown.strip_prefix(text.as_str())
        {
            text.push_str(added);
            return;
        }
        for at in (self.run_from..self.entries.len()).rev() {
            if matches!(
                self.entries[at],
                Entry::Assistant { .. } | Entry::Handover { .. }
            ) {
                self.remove_row(at);
            }
        }
        for entry in rows {
            self.push_row(entry);
        }
    }

    /// Stamps the thinking the reply has just finished with how long it ran. Does nothing when no
    /// thinking is open.
    pub(super) fn close_thinking(&mut self) {
        let Some(since) = self.thinking_since.take() else {
            return;
        };
        if let Some(index) = self
            .entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::Thinking { seconds: None, .. }))
            && let Entry::Thinking { seconds, .. } = &mut self.entries[index]
        {
            *seconds = Some(since.elapsed().as_secs());
            self.touch_row(index);
        }
    }

    pub(super) fn append_thinking(&mut self, delta: &str) {
        if let Some(Entry::Thinking {
            text,
            streaming: true,
            ..
        }) = self.last_row_mut()
        {
            text.push_str(delta);
            return;
        }
        if delta.trim().is_empty() {
            self.blank_thinking.push_str(delta);
            return;
        }
        let mut text = std::mem::take(&mut self.blank_thinking);
        text.push_str(delta);
        self.run_raw.clear();
        self.thinking_since = Some(Instant::now());
        self.push_row(Entry::Thinking {
            text,
            streaming: true,
            seconds: None,
            tokens: None,
            cut: false,
        });
    }

    /// Ends every streaming entry, so the next text starts a row of its own.
    pub(super) fn settle_streaming(&mut self) {
        self.close_thinking();
        self.blank_text.clear();
        self.blank_thinking.clear();
        self.run_raw.clear();
        for index in 0..self.entries.len() {
            match &mut self.entries[index] {
                Entry::Assistant { streaming, .. } if *streaming => *streaming = false,
                Entry::Thinking { streaming, .. } if *streaming => *streaming = false,
                _ => continue,
            }
            self.touch_row(index);
        }
    }

    /// Settles the pending card of call `id`. A card a reply already settled as aborted or failed
    /// keeps its status when a late result arrives.
    pub(super) fn finish_tool(&mut self, id: &str, outcome: Outcome) {
        let surface = match outcome.status {
            ToolStatus::Ok => Some(FxSurface::ToolDone),
            ToolStatus::Failed => Some(FxSurface::ToolFailed),
            _ => None,
        };
        let settled = settle_card(&mut self.entries, id, outcome);
        if let Some(row) = settled {
            self.touch_row(row);
        }
        if let Some(row) = settled
            && let Some(surface) = surface
        {
            self.sidebar.fx_trigger(surface, Some(row));
        }
        self.sync_running_fx();
    }
}
