//! The chat view model: what the painter draws. frank-chat-state builds these entries from agent events
//! and hands the painter a borrowed `ChatScreen` each frame.

use std::cell::Cell;

use super::footer::{FooterData, LiveRow};
use super::panel::{IssueShape, PanelView};
use super::select_list::SelectList;
use super::selection::Selection;
use super::vim::VimView;
use frank_tui::fx::FxAnchors;
use frank_tui::scroll::ScrollView;
use ratatui::text::Line;

/// The body of a script's notice: a user row whose whole text is one `<system-notice>` envelope, as
/// `frank msg` sent from a shell wraps it. It draws as a notice row; the row stays a user row for
/// counting and selection. A held notice joined with a prompt he typed after it is not one envelope:
/// `None`, so the row draws as his message. `None` for any other text.
pub fn script_notice_body(text: &str) -> Option<&str> {
    let body = text
        .trim()
        .strip_prefix("<system-notice>")?
        .strip_suffix("</system-notice>")?
        .trim();
    (!body.contains("</system-notice>")).then_some(body)
}

/// One item in the transcript, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    User {
        text: String,
        /// `HH:MM:SS`, drawn after the label.
        time: String,
        /// The images pasted into the message, drawn under its text. Empty when pasted images do not draw.
        images: Vec<PastedImage>,
        /// True when Frank wrote the row, not the user: a loop run, a plan prompt, a wake, a goal round
        /// or another harness message drawn as a user row. Never his question for `buried_answer`.
        harness: bool,
    },
    Assistant {
        text: String,
        /// True while the reply streams; the stream cursor is drawn after the last glyph.
        streaming: bool,
        /// `HH:MM:SS`, set when the reply ends. `None` while it streams.
        time: Option<String>,
        /// True when Escape cut the reply short; the transcript draws the interrupted notice after the text.
        interrupted: bool,
    },
    Thinking {
        text: String,
        streaming: bool,
        /// How long the model thought, in whole seconds, once text or a tool call followed it. `None`
        /// while it thinks and for thinking a session replay draws, which records no start.
        seconds: Option<u64>,
        /// True when Escape ended the turn while the model was still thinking, so no reply followed.
        /// The text stays shown: folding it would make the interrupted turn look empty.
        cut: bool,
        /// The reply's reasoning tokens, stamped on its last thinking row when it finishes. `None`
        /// until then and for thinking with no reported reasoning count.
        tokens: Option<u64>,
    },
    Tool(ToolCard),
    /// A failed request, drawn in the failure colour. `count` is how many times the same failure
    /// repeated in a row; the row is drawn once with the count.
    Error {
        text: String,
        count: u32,
    },
    /// Command output or status, drawn dim with no label. May hold several lines, such as the dequeue result.
    Notice(String),
    /// A harness message drawn as a tool card: a title and its items, framed like a tool call. It is
    /// not a tool call, so turn folding never counts it and a reply's grouping never takes it.
    Note(ToolCard),
    /// A round's hand-over block. Folded it is one row, `head` and how many `more` next steps there
    /// are; the expand key draws `full` in its place, in the reply's own text style. A block still
    /// being written has an empty `full` and keeps its row.
    Handover {
        head: String,
        more: usize,
        /// The hand-over waits on the user, so its row takes the normal text colour.
        waits: bool,
        full: String,
    },
    /// A settled child's result, drawn as one card: a rail, a glyph header and the body folded to a
    /// few rows.
    Message(AgentMessage),
    /// The rows of one `<mail-pointers>` record: one line per pointer, drawn in the queued-message
    /// colour with no gap between them.
    Pointers(Vec<MailPointer>),
    /// The messages this chat's own lanes sent each other with no other entry between them, oldest
    /// first. Drawn dim, one line each. They are on the screen only: no session holds them.
    AgentNotes(Vec<AgentNote>),
}

/// One closed turn's footer line, drawn by the redesign under the reply that ended the turn. The
/// transcript keys it to the row it closes on; `None` fields draw nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnLine {
    /// The turn's prompt clock as `HH:MM`, or the reply's own clock when the turn had no prompt.
    pub time: String,
    /// The closing reply's model as `provider/id`.
    pub model: String,
    /// The closing reply's reasoning effort level, when it reported one.
    pub effort: Option<String>,
    /// Prompt to reply, in whole seconds, when both stamps were known.
    pub secs: Option<u64>,
    /// The turn's total tokens (input, output, cache read and write), when every count was known.
    pub tokens: Option<u64>,
    /// Cache hit percentage over the turn's prompt, when the prompt total was non-zero.
    pub cache_percent: Option<f64>,
}

/// Where an entry sits in a turn the harness opened. Classic folds the turn's machinery to one row
/// while its bodies are folded: `Opener` draws that row and carries how many tool cards the turn
/// holds, `Member` draws nothing, `Plain` draws as it always did. Thinking rows are never `Member`
/// (they follow `expanded_thinking` only), and the assistant's reply text is always `Plain`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnFold {
    #[default]
    Plain,
    Opener { tools: u16 },
    Member,
}

/// One row of the session column's Jump section: a user message and where its entry sits in the
/// transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JumpRow {
    /// Index of the message's entry in the transcript entries.
    pub entry: usize,
    /// The message's first line, uncut; the column cuts it to its width with the look's ellipsis.
    pub preview: String,
}

/// A pasted image's transcript card, already sized by frank-chat-state: its full size, its payload size
/// and its RGB8 thumbnail. `rgb` is empty when the card has no thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedImage {
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub mime: String,
    pub rgb: Vec<u8>,
    pub thumb_w: u16,
    pub thumb_h: u16,
    /// The kitty image id the terminal stores the thumbnail under; 0 when none.
    pub kitty_id: u32,
    /// The card's PNG bytes, base64. Empty when no PNG is available.
    pub png_base64: std::sync::Arc<str>,
    /// The SHA-256 of the PNG bytes, the id a native surface's `image` node names. Empty without PNG bytes.
    pub blob_id: String,
}

/// One line of a `Pointers` entry, already rendered by frank-chat-state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailPointer {
    /// The `mail:<seq>` card the line points at, so that card is not drawn again. `None` for the
    /// line that counts the mail left out of the record.
    pub id: Option<String>,
    /// The line's text, cut to the width when drawn.
    pub text: String,
}

/// One message of an `AgentNotes` entry, sent by one lane to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentNote {
    pub from: String,
    pub to: String,
    /// The whole message, already trimmed and free of terminal sequences.
    pub text: String,
}

/// A message card's content, already filled in by frank-chat-state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMessage {
    /// The dedupe key, `mail:<seq>` or `task-result:<id>`. Not drawn.
    pub id: String,
    /// The header text after the agent glyph, already filled in.
    pub head: String,
    /// `HH:MM:SS`, drawn after the header.
    pub time: String,
    /// The verdict word drawn after the header, or `None` when there is none.
    pub badge: Option<Badge>,
    /// The full text, already trimmed. The painter folds it to `hubCardLines` rows.
    pub body: String,
}

/// The verdict a message card's header shows, such as `ok` or `failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub word: String,
    /// True when the verdict is a failure, drawn in the failure colour.
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCard {
    /// The agent's tool call id. frank-chat-state uses it to match the result to this card; not drawn.
    pub id: String,
    pub name: String,
    /// Compact argument text, such as `path: src/main.rs`. Empty when the call has none.
    pub args: String,
    /// Dim header suffix the tool and its result make, such as `exit 1 · 20s`. Empty when there is none.
    pub note: String,
    pub status: ToolStatus,
    /// When a pending call started. The header draws the seconds since then in place of `note`.
    pub started: Option<std::time::Instant>,
    /// What the card draws under the header. Empty while pending.
    pub body: CardBody,
}

/// A `read` of an image file: the facts `read` put in its result's `details.image`, and the
/// result text the classic card draws. Under the redesign the card draws the facts row and, when
/// the active model took no image input, the not-sent row; classic draws `text` as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRead {
    /// The result text, as the tool wrote it.
    pub text: String,
    /// The MIME type of the image copy the result describes: the attached copy's when one was attached.
    pub mime: String,
    /// Width and height in pixels of that copy.
    pub width: u32,
    pub height: u32,
    /// The byte length of that copy.
    pub bytes: u64,
    /// The active model's name when the result says the image was not attached, so that model takes no image input.
    pub not_sent: Option<String>,
}

/// A tool card's body. A typed tool hands the painter its own rows, so the painter never reads a
/// status or a line kind out of text the task itself could contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardBody {
    /// The result text, drawn in the tool body colour.
    Text(String),
    /// A `read` of an image file.
    Image(ImageRead),
    /// The result text with each `needle` in it drawn in the select-match colour, bold.
    Matches { text: String, needle: String },
    /// A display diff; a `+` row takes `diffAdd`, a `-` row `diffRemove` and any other row `diffContext`.
    Diff(String),
    /// The rows a `todo` result's phases make, in list order.
    Todo(Vec<TodoRow>),
    /// The open rows of a list a run stopped on, drawn as the warning-colour reminder card.
    TodoReminder(Vec<TodoRow>),
    /// A harness message's items: closed to the first item's first line, expanded item by item.
    Note(Vec<NoteItem>),
    /// The Rules card's rows: one per rule that fired, in the order each first fired.
    Rules(Vec<RuleCardRow>),
    /// The Decisions card's rows: one per decision, in the order each was made. A decision-model
    /// call and a regex or code check draw the same way, told apart by `DecisionRow::kind`.
    Decisions(Vec<DecisionRow>),
    /// A failed result whose text is `output` followed by the `error` line, which draws in `toolFail`.
    Failure { output: String, error: String },
    /// The live rows of a `task` card, one per child, in spawn order.
    Lanes(Vec<LaneRow>),
}

/// One item of a harness message card. `label` is the `Rule n` a numbered rule carries; `action` is the
/// text after a `DO NOW:` line; `text` is every other word of the item, one line per line of the item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteItem {
    pub label: Option<String>,
    pub action: Option<String>,
    pub text: String,
}

/// One child's row on a live `task` card. The painter draws the glyph of `status`, then `lead`,
/// then `brief` under it when the transcript is expanded, or `hint` in its place when collapsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRow {
    pub status: LaneStatus,
    /// Milliseconds the child has run, which picks the spinner frame while it runs.
    pub elapsed_ms: u64,
    /// The child's short name, drawn first on the row.
    pub name: String,
    /// The facts drawn after the name, already rendered, such as `12s · generating · 4.2k tok`.
    pub lead: String,
    /// The child's brief, one entry per line.
    pub brief: Vec<String>,
    /// The row drawn in place of the brief while the card is collapsed.
    pub hint: Option<String>,
    /// The child's newest lines read from its session file while it runs, oldest first. The chat
    /// sets it; the tool never does. Empty draws nothing.
    pub tail: Vec<String>,
    /// The child id a click on this row opens, empty when the row opens nothing.
    pub id: String,
}

/// The four states a child's row on a live `task` card draws: a spinner while it runs, then the
/// success, failure or cancelled glyph once it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// One rule on the Rules card: how often it fired, the matched text of its last fire and its body.
/// Built from the rule-interrupt custom messages; `first_ms` and `last_ms` are their timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCardRow {
    pub rule: String,
    pub count: u32,
    /// The decoded `Matched:` text of the newest fire; empty when the fire matched no text.
    pub last_matched: String,
    /// The rule body the newest fire carried.
    pub body: String,
    pub first_ms: i64,
    pub last_ms: i64,
    /// How many of the fires stopped a reply. Each of those draws its own card where it happened, so
    /// the chat's Rules card leaves out a row with no other fire. The side panel lists it all the same.
    pub stops: u32,
}

/// Which side of a decision made it: the decision model, or a regex or code check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionKind {
    /// A decision-model call; the row draws `decision`.
    Model,
    /// A regex, a word list or another code check; the row draws `code`, so the two are never
    /// taken for each other.
    Code,
}

impl DecisionKind {
    /// The word the row draws first.
    pub fn label(self) -> &'static str {
        match self {
            Self::Model => "decision",
            Self::Code => "code",
        }
    }
}

/// One decision on the Decisions card: what was decided, who decided it and what changed. Built
/// from a `decision_calls` row (`decision_calls::line`) for a decision-model call, and from a rule
/// fire for a code check. `at_ms` is the decision's own timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRow {
    pub kind: DecisionKind,
    /// The question name (a decision-model call) or the rule or check name (a code decision).
    pub name: String,
    /// The answer, the model, the latency, the cost and the effect, or what the rule did, already
    /// rendered as one line.
    pub detail: String,
    pub at_ms: i64,
}

/// One row of a `todo` card body, as the tool produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoRow {
    /// A phase heading; the painter draws it after `todoHeadingPrefix`.
    Phase(String),
    /// A task row: its `todoStatusMarker` and `todoStatusColour`, then the text, then `todoBlockedSuffix` filled with the blocker when it has one.
    Task {
        status: TodoStatus,
        text: String,
        blocker: Option<String>,
    },
}

/// The status a `todo` task carries, which picks its marker and colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Done,
    Abandoned,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Ok,
    Failed,
    /// The user ended the call, which is their answer and not a failure.
    Cancelled,
}

/// What the running turn is doing, which picks the status row's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyPhase {
    /// Waiting on the model, or it is reasoning.
    Thinking,
    /// The reply's text is streaming.
    Replying,
    /// A tool call is running.
    Tool,
    /// A failed request waits out its retry delay.
    Retry,
    /// A compaction's summary is being made.
    Compacting,
    /// The chat is reattaching to the daemon
    Reattaching,
}

/// The status row shown while a turn runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy<'a> {
    /// Index into the phase's frame set (`Look::busy_spinners`), already reduced modulo the frame count.
    pub frame: usize,
    pub elapsed_secs: u64,
    pub phase: BusyPhase,
    /// Whether the interrupt key would stop a reply, so the redesign cue names two presses. From ChatState::stops_reply().
    pub stops_reply: bool,
    /// The interrupt hint drawn after the seconds, already filled in; empty draws none.
    pub hint: &'a str,
    /// The live figures drawn after the hint. `None` draws none.
    pub live: Option<&'a LiveRow>,
}

/// The queued messages drawn above the input box. Steering comes before follow-ups, the order the
/// agent takes them in; each list is oldest first.
#[derive(Debug, Clone, Default)]
pub struct PendingRows<'a> {
    pub steering: &'a [String],
    pub follow_up: &'a [String],
    /// The hint rows under the queued messages, already naming the keys.
    pub hints: Vec<String>,
}

/// A question in the read-only batch overview, with the suggested option's label if it names an existing option.
#[derive(Debug, Clone, Copy)]
pub struct AskSummary<'a> {
    pub question: &'a str,
    pub recommendation: Option<&'a str>,
}

/// The ask picker the `ask` tool opens above the input box.
#[derive(Debug, Clone)]
pub struct AskView<'a> {
    pub question: &'a str,
    /// Position of the focused question among the asked questions, `(index, total)`, both 1-based.
    pub progress: Option<(usize, usize)>,
    /// All questions in request order for a batch, including the focused question; empty for a single question.
    /// These summaries are not option rows and cannot be selected.
    pub batch: Vec<AskSummary<'a>>,
    /// The model's option labels with their optional descriptions, then the Other row. The picker draws the Done row of a multi-select question and the recommended suffix; the labels here carry neither.
    pub options: Vec<(String, Option<&'a str>)>,
    /// Checkbox state of a multi-select question, one per model option in order. The Other and Done rows get no box. `None` for a single-choice question.
    pub checked: Option<Vec<bool>>,
    /// Index of the recommended option. Set only for a single-choice question whose recommended index is in range.
    pub recommended: Option<usize>,
    /// Index of the highlighted option.
    pub cursor: usize,
    /// The answer editor's lines and cursor `(line, column)`, drawn in place of the options.
    pub editor: Option<(&'a [String], (usize, usize))>,
    /// The fx preset a preview card loops over the picker. `ask_picker::lines` draws the card above the options.
    pub preview: Option<&'a str>,
    /// Whether the interrupt key would stop a running reply, so the help row draws `askHelpTwice`.
    pub stops_reply: bool,
    /// The chat box holds a draft, so a printable key types into it and the help row names no printable verdict key.
    pub draft: bool,
}

/// The startup wordmark's leading transcript rows: its header text and colours.
#[derive(Debug, Clone, Copy)]
pub struct StartupBlock<'a> {
    pub header: frank_tui::wordmark::Header<'a>,
    pub palette: frank_tui::wordmark::Palette,
}

/// Everything `draw` needs for one frame.
#[derive(Debug, Clone)]
pub struct ChatScreen<'a> {
    /// The startup wordmark drawn as the transcript's leading rows. `None` draws no block.
    pub startup: Option<StartupBlock<'a>>,
    pub entries: &'a [Entry],
    /// The rev of each entry in `entries`, which the transcript cache compares. Empty, or any length
    /// other than `entries`' own, makes the cache compare the entries themselves.
    pub entry_revs: &'a [u64],
    /// The fold mark of each entry in `entries`, parallel to it. Empty, or any length other than
    /// `entries`' own, folds nothing.
    pub turn_folds: &'a [TurnFold],
    /// The closed turns' footer lines, keyed by the entry index each closes. The redesign draws a
    /// row per line whose entry the transcript window shows; empty draws nothing.
    pub turn_lines: &'a [(usize, TurnLine)],
    /// The input buffer's lines.
    pub input: &'a [String],
    /// The byte ranges of each input line that hold a magic keyword, painted in `Look::input_keyword`.
    pub input_keywords: &'a [Vec<(usize, usize)>],
    /// Cursor in the input: (line index, column in characters).
    pub cursor: (usize, usize),
    /// The first visual row of the input the box shows. The draw reads it and writes it back, so a
    /// draft taller than the box scrolls only when the cursor row leaves the window.
    pub input_scroll: &'a Cell<usize>,
    /// The input's vim state, drawn as the mode beside the box title and a Visual selection over
    /// the selected characters. `None` when `tui.vimMode` is off.
    pub vim: Option<VimView>,
    pub busy: Option<Busy<'a>>,
    /// A hint drawn on the status row, such as the quit confirmation. While a reply runs it replaces the label and the elapsed time.
    pub hint: Option<&'a str>,
    /// Whether thinking blocks show their full text rather than the folded head.
    pub expanded_thinking: bool,
    /// Whether tool, error, message and note bodies show every row rather than the folded ones.
    /// True when tool bodies show in full, not cut to the collapsed limit.
    pub expanded_bodies: bool,
    /// The footer row: spinner, timing, model, context and cost.
    pub footer: FooterData,
    /// Queued steering and follow-up messages, drawn above the input box.
    pub pending: PendingRows<'a>,
    /// The slash-command list, or the `@` file list, drawn under the input box. `None` when no list is open.
    pub popup: Option<&'a SelectList>,
    /// The open popup lists `@` file mentions; the native surface sends it as `dock.at`, not `dock.pop`.
    pub popup_files: bool,
    /// The transcript's window over the derived rows.
    pub scroll: &'a ScrollView,
    /// Whether older messages the daemon holds are not loaded yet. The native surface then offers a `Load earlier
    /// messages` button at the top of its transcript. False in every other view.
    pub earlier: bool,
    /// The session tree rows, drawn over the whole screen instead of the transcript when set.
    pub tree: Option<&'a [Line<'static>]>,

    /// The ask picker drawn above the input box. `None` when no question is open.
    pub ask: Option<AskView<'a>>,
    /// The gated call waiting for a verdict: its title, arguments and key hint. `None` when no
    /// call waits. Drawn above the input box, ahead of the ask picker's rows.
    pub approval: Option<crate::approval_row::ApprovalRow<'a>>,
    /// The side panel, drawn over the chat. `None` leaves the panel closed.
    pub panel: Option<&'a PanelView>,
    /// The `/btw` side question's card, drawn in the transcript's top-right corner. `None` hides it.
    pub btw_card: Option<&'a [Line<'static>]>,
    /// The `/issue` side question's card, drawn in the shape `issue_shape` names. `None` hides it.
    pub issue_card: Option<&'a [Line<'static>]>,
    /// Where `issue_card` is drawn: the transcript's foot or a centred popup.
    pub issue_shape: IssueShape,
    /// The one-row `/issue` sidechat strip, drawn only with `panel.issueShape` drawer. `None` draws no strip.
    pub side_strip: Option<Line<'static>>,
    /// Whether the composer holds the keys. `panel.focusMark` draws its border in `focusAccent` while
    /// so, and in `panelBorder` while a painted side panel holds them instead.
    pub composer_focused: bool,
    /// The transcript entry or panel tab each live effect was triggered on, so the painter can
    /// place it.
    pub fx: FxAnchors,
    /// The text a drag has covered in the transcript, painted with the theme's `selectionBg` and
    /// `selectionFg`. `None` paints no selection.
    pub selection: Option<Selection>,
}
