//! The side panel's lane chats: the lanes the operator opens or tiles, each drawn as a read-only chat
//! in the panel body by the same `draw_chat` the main chat uses, with one composer per tile that
//! sends to its lane. The chat owns the read-only view (`ChatState::open_read_only`), the transcript
//! drawing (`frank_tui_chat::chat::draw_chat`) and the input box; this file only wires them to the
//! panel's detail trait. A tile's composer takes the main composer's external editor key, clipboard
//! paste and `@` file popup; slash commands stay out of it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use frank_archive::index::ArchiveLocation;
use frank_archive::session_archive::{self, SessionRow};
use frank_runtime::runtime::setup::Setup;
use frank_settings::chat::{ChatSettings, TimestampZone};
use frank_settings::daemon::DaemonSettings;
use frank_settings::devices::LOCAL_ID;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::tool_tuning::ReadToolSettings;
use frank_settings::tui::TuiSettings;
use frank_sidebar::lane_detail::AgentDetail;
use frank_sidebar::{LaneMeta, inbox_reply_box, lane_meta, state_dot, sum_text};
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::lanes::Lanes;
use frank_rpc::commands::msg::Msg;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::{LaneRow, ServerMsg};
use frank_fmt::text::fill;
use frank_theme::chat_theme;
use frank_tui::autocomplete::{AutocompleteProvider, CombinedAutocompleteProvider};
use frank_tui::fx::FxAnchors;
use frank_tui_chat::chat::model::Entry;
use frank_tui_chat::chat::selection::RowMap;
use frank_tui_chat::chat::{
    Busy, BusyPhase, ChatPlace, ChatScreen, FooterData, IssueShape, Look, PendingRows, Viewport,
    draw_chat,
    transcript,
};
use frank_types::{LaneLive, LaneState, LiveBlock, now_ms};
use frank_panel_wire::{AgentInfo, LaneInfo, SessionRowView, SubagentState};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tokio::sync::{Notify, watch};

use crate::app::Flow;
use crate::app::clock::{frame_period, paced_reveal, phase_frame};
use crate::app::feed::RETRY;
use crate::app::keys::{self, ViewKey};
use crate::app::popup_keys::{file_provider, popup_key};
use crate::app::{panel, slash};
use crate::commands::copy::to_clipboard;
use crate::input::InputBuffer;
use crate::keymap::{Action, ChatKeys};
use crate::keys::key_id;
use crate::look_map;
use crate::prefs::ChatPrefs;
use crate::state::{ChatState, ChildMark, Clipboard, Overlay, ScanDone, read_clipboard};
use frank_lane_commands::lane_cmd::revive_op;

/// The rows of the classic design's reply box.
const REPLY_ROWS: u16 = 3;

/// The tile's notice when the clipboard holds an image, which the lane send path cannot carry.
const IMAGE_NOTICE: &str = "a reply to a lane carries text only, so the image was not pasted";

/// The notice a transcript file that is not on disk shows while its archived rows are read.
const LOADING_TRANSCRIPT: &str = "loading transcript";

/// What the feed says of one Agents row: its transcript file, the reply text a lane on another
/// machine is streaming (the feed carries no other live state), and the header the view draws.
#[derive(Default)]
struct Transcript {
    /// Whether the feed's lane list names this row; an agent row with no lane is not one.
    lane: bool,
    /// Whether the row is a held root session: shown from its file and sent to by mail, not a lane.
    session: bool,
    path: Option<PathBuf>,
    /// The reply text of the feed's last snapshot. A tile draws it only for a lane another machine
    /// runs, which the poll cannot see; a local lane's live state is `LIVE`'s.
    streaming: Option<String>,
    head: Option<Head>,
    /// The machine the lane runs on, as the lane list names it; empty for an agent row with no lane.
    host: String,
    /// The settled state word the no-transcript message names, set when the row is not running; the
    /// error a lane row carries sits beside it.
    settled: Option<&'static str>,
    error: Option<String>,
    /// The lane the feed says revived this one.
    successor: Option<String>,
    /// When a running row's current turn began, on this machine's clock: its open model request's
    /// start, held until the next one. A row the feed gives no request start counts from when the
    /// feed first showed it running. `None` while it is not running.
    turn_since: Option<Instant>,
    /// The open request's wait as this snapshot gave it, so a snapshot read again moves nothing.
    waiting_ms: Option<u64>,
    /// The settle time of the run this lane row shows; an opened failure is kept under it.
    run: Option<u64>,
}

impl Transcript {
    /// Whether the feed names the row as running on another machine.
    fn elsewhere(&self) -> bool {
        !self.host.is_empty() && self.host != LOCAL_ID
    }
}

/// The lane view's header for one row: its name, seat and state word.
struct Head {
    name: String,
    seat: String,
    state: &'static str,
}

/// Each row's transcript and streaming text, keyed by the Agents row id. Written by the feed thread
/// and read on the panel thread, so it lives behind a `Mutex`.
static TRANSCRIPTS: Mutex<BTreeMap<String, Transcript>> = Mutex::new(BTreeMap::new());

/// What a send's thread has to tell the tile it came from: the lane it was for, the text it did not
/// deliver (`None` when the lane took it and the daemon only warned) and the line to show. The panel
/// thread takes the ones for a tiled lane on its next tick and puts the text back into that lane's
/// composer.
struct Failed {
    lane: String,
    text: Option<String>,
    message: String,
}

static FAILED: Mutex<Vec<Failed>> = Mutex::new(Vec::new());

/// The look of a theme that changed while the panel runs, until the view's next paint takes it.
static NEW_LOOK: Mutex<Option<(Look, chat_theme::Look)>> = Mutex::new(None);

/// Leaves the look of a theme that changed for the lane view's next paint.
pub(crate) fn set_look(look: Look, texts: chat_theme::Look) {
    *NEW_LOOK.lock().unwrap_or_else(PoisonError::into_inner) = Some((look, texts));
}

/// Makes a chat's look a tile's.
fn tile_look(look: &mut Look) {
    // The footer and top bar belong to the main session, not a tile's chat.
    look.footer.segments.clear();
    look.topbar.enabled = false;
    look.focus_mark = true;
    look.theme.input_placeholder = "message this agent".to_owned();
}

/// The lanes whose chat is tiled in the open lane view, `None` while no lane chat is open. Only
/// these lanes' streaming reply texts are kept in the feed's snapshots.
static VIEWED: Mutex<Option<BTreeSet<String>>> = Mutex::new(None);

/// The finished runs whose chat was open in the lane view and no longer is, keyed by `opened_key`. Written by
/// `publish_viewed`.
static OPENED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// The finished runs this process has shown in the lane view and closed again, keyed by `opened_key`: `listed_lanes`
/// drops a failed one, since its failure was read. A revived run is a new key.
pub(crate) fn opened() -> BTreeSet<String> {
    OPENED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The held root session the view shows and has focus on, `None` when it shows a lane or nothing, or
/// is hidden. Written by `publish_viewed`.
static VIEWED_SESSION: Mutex<Option<String>> = Mutex::new(None);

/// The session id of the held root session the side panel shows and has focus on in its tiles, `None`
/// when the panel shows a lane, nothing, or is hidden.
pub(crate) fn viewed_session() -> Option<String> {
    VIEWED_SESSION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The rows of a streaming lane's reply the Agents tree draws (`REPLY_LINES` in frank-sidebar `agents.rs`).
const TREE_REPLY_ROWS: usize = 2;

/// How many characters fill those rows at the terminal's width, which no column is wider than; 0 while the column
/// draws neither the Agents nor the Home tree.
static TREE_REPLY_CHARS: AtomicUsize = AtomicUsize::new(0);

/// The reply texts on screen, which is what this process asks the daemon's feed for.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct FeedLanes {
    /// The lanes whose whole text is drawn: an open lane view's tiles, else none.
    pub(crate) viewed: BTreeSet<String>,
    /// How many characters of the end of every other lane's text the tree draws; 0 while it is not drawn or a lane
    /// view is open.
    pub(crate) reply_chars: usize,
}

impl FeedLanes {
    /// Subscribes `client` to the feed with these texts, in place of a subscription it holds.
    pub(crate) async fn subscribe(
        self,
        client: &mut UnixClient,
        process_list: bool,
    ) -> Result<(), ClientError> {
        client.set_reply_chars(self.reply_chars);
        client.subscribe_viewed(process_list, Some(self.viewed)).await
    }
}

static FEED_LANES: LazyLock<watch::Sender<FeedLanes>> =
    LazyLock::new(|| watch::Sender::new(FeedLanes::default()));

/// Follows the reply texts on screen.
pub(crate) fn feed_lanes() -> watch::Receiver<FeedLanes> {
    FEED_LANES.subscribe()
}

/// Records the width in columns of the terminal the column draws the tree in, 0 while it does not draw the tree.
pub(crate) fn set_tree_drawn(columns: u16) {
    TREE_REPLY_CHARS.store(TREE_REPLY_ROWS * usize::from(columns), Ordering::Relaxed);
    publish_feed_lanes();
}

fn publish_feed_lanes() {
    let tiles = VIEWED.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let lanes = FeedLanes {
        reply_chars: if tiles.is_none() { TREE_REPLY_CHARS.load(Ordering::Relaxed) } else { 0 },
        viewed: tiles.unwrap_or_default(),
    };
    FEED_LANES.send_if_modified(|held| {
        let changed = *held != lanes;
        *held = lanes;
        changed
    });
}

/// What the polled lanes are producing now: thinking, reply text, tool calls being written and tool
/// calls running. Locks are taken in the order `LIVE`, `VIEWED`,
/// `TRANSCRIPTS`, and `VIEWED` is never held while another is taken.
struct Live {
    /// Whether the poll thread runs.
    polling: bool,
    /// Each asked lane's live state, empty when it produces nothing; a lane not asked has no entry.
    lanes: BTreeMap<String, LaneLive>,
    /// The Unix second of the last publish that had a running call, `None` when it had none.
    second: Option<u64>,
}

static LIVE: Mutex<Live> = Mutex::new(Live {
    polling: false,
    lanes: BTreeMap::new(),
    second: None,
});

/// Set while a lane chat wants a frame nobody has painted yet.
static FRAME_DUE: AtomicBool = AtomicBool::new(false);

/// Wakes `frame_wanted` when `FRAME_DUE` is set.
static FRAME_NEWS: Notify = Notify::const_new();

/// Set by `tick`, which runs only on a paint, and taken by a publish that asks for a frame.
static PAINTED: AtomicBool = AtomicBool::new(false);

/// Asks the loop that paints the panel for another frame.
pub(crate) fn want_frame() {
    FRAME_DUE.store(true, Ordering::Release);
    FRAME_NEWS.notify_one();
}

/// Whether a lane chat asked for a frame since the last call. A panel that is not painted asks for
/// at most one, so nothing keeps the clock running behind it.
pub(crate) fn take_frame() -> bool {
    FRAME_DUE.swap(false, Ordering::AcqRel)
}

/// Set while a spinner's next frame is being timed.
static SPIN_ARMED: AtomicBool = AtomicBool::new(false);

/// Asks for a frame once `period` has passed, unless one is already timed. Only a paint calls it, so
/// the spinner stops with the painting or with the last running tile.
fn want_frame_after(period: Duration) {
    if !SPIN_ARMED.swap(true, Ordering::AcqRel) {
        std::thread::spawn(move || {
            std::thread::sleep(period);
            SPIN_ARMED.store(false, Ordering::Release);
            want_frame();
        });
    }
}

/// Resolves when a lane chat wants a frame and `earliest` has passed; waits without a timer while
/// none does.
pub(crate) async fn frame_wanted(earliest: Instant) {
    loop {
        if FRAME_DUE.load(Ordering::Acquire) {
            tokio::time::sleep_until(earliest.into()).await;
            FRAME_DUE.store(false, Ordering::Release);
            return;
        }
        FRAME_NEWS.notified().await;
    }
}

/// The lanes to ask the daemon for: the viewed lanes of this machine that have not settled. `None`
/// once the view is hidden, which ends the poll.
fn polled_lanes() -> Option<Vec<String>> {
    let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    let viewed = VIEWED.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let Some(viewed) = viewed else {
        live.polling = false;
        live.lanes.clear();
        return None;
    };
    let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
    Some(
        viewed
            .into_iter()
            .filter(|lane| {
                map.get(lane)
                    .is_some_and(|row| row.lane && !row.elsewhere() && row.settled.is_none())
            })
            .collect(),
    )
}

/// Replaces the live state with the last round's answers. A change, or a new second while a call
/// runs (its card counts seconds), asks for a frame if the view was painted since the last publish
/// that did; else one is already pending or nothing paints.
fn publish_live(lanes: BTreeMap<String, LaneLive>) {
    let second = lanes
        .values()
        .any(|lane| !lane.running.is_empty())
        .then(|| now_ms() / 1000);
    let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    if live.lanes != lanes || live.second != second {
        live.lanes = lanes;
        live.second = second;
        if PAINTED.swap(false, Ordering::AcqRel) {
            want_frame();
        }
    }
}

/// What each of `lanes` is producing, over `client`, which is connected on first use. A daemon that
/// sends no live state sends only the streaming reply text.
async fn ask_live(
    client: &mut Option<UnixClient>,
    socket: &Path,
    lanes: Vec<String>,
) -> Result<BTreeMap<String, LaneLive>> {
    let client = match client {
        Some(client) => client,
        None => {
            let mut connected = UnixClient::connect(socket).await?;
            connected.hello().await?;
            client.insert(connected)
        }
    };
    let mut answers = BTreeMap::new();
    for lane in lanes {
        let op = Op::Lanes(Lanes {
            lane: Some(lane.clone()),
            running_or_under: None,
        });
        let ServerMsg::Lanes { lanes: rows, .. } = client.call(op).await? else {
            bail!("the daemon did not answer for lane {lane}");
        };
        let live = rows.into_iter().next().map(|row| {
            row.live
                .unwrap_or_else(|| LaneLive::from_text(row.streaming.unwrap_or_default()))
        });
        answers.insert(lane, live.unwrap_or_default());
    }
    Ok(answers)
}

/// Asks the daemon every `period` for the viewed lanes' live state, until the view hides.
async fn poll_live(socket: PathBuf, period: Duration) {
    let mut client = None;
    while let Some(lanes) = polled_lanes() {
        if lanes.is_empty() {
            publish_live(BTreeMap::new());
            tokio::time::sleep(period).await;
            continue;
        }
        match ask_live(&mut client, &socket, lanes).await {
            Ok(answers) => {
                publish_live(answers);
                tokio::time::sleep(period).await;
            }
            // The daemon is gone or restarting: keep what is shown and connect again.
            Err(_) => {
                client = None;
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// Whether `lane`'s streaming reply is wanted: true while no lane chat is open, or while the lane is
/// one of the open view's tiles.
pub(crate) fn streams(lane: &str) -> bool {
    VIEWED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_none_or(|viewed| viewed.contains(lane))
}

/// Rebuilds the transcript index from one daemon document: every lane, then each agent, keyed by its
/// Agents row id (the lane id when the agent has one, else its id). A key's first transcript path and
/// first header win.
pub(crate) fn remember(lanes: &[LaneInfo], agents: &[AgentInfo], sessions: &[SessionRowView]) {
    let mut map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = std::mem::take(&mut *map);
    for lane in lanes {
        map.insert(
            lane.id.clone(),
            Transcript {
                lane: true,
                session: false,
                path: lane.transcript.clone(),
                streaming: if streams(&lane.id) {
                    lane.streaming.clone()
                } else {
                    None
                },
                head: Some(Head {
                    name: lane.label.clone().unwrap_or_else(|| lane.id.clone()),
                    seat: lane.seat.clone(),
                    state: lane.state.as_str(),
                }),
                host: lane.host.clone(),
                settled: (!matches!(lane.state, LaneState::Running | LaneState::Unknown))
                    .then(|| lane.state.as_str()),
                error: lane.error.clone(),
                successor: None,
                turn_since: None,
                waiting_ms: lane.request.as_ref().map(|request| request.waiting_ms),
                run: lane.settled_ms,
            },
        );
    }
    for lane in lanes {
        if let Some(replaced) = &lane.revived_from
            && let Some(row) = map.get_mut(replaced)
        {
            row.successor = Some(lane.id.clone());
        }
    }
    for agent in agents {
        let key = agent.lane.clone().unwrap_or_else(|| agent.id.clone());
        let row = map.entry(key).or_default();
        if let Some(path) = &agent.transcript {
            row.path.get_or_insert_with(|| path.clone());
        }
        row.head.get_or_insert_with(|| Head {
            name: agent.label.clone().unwrap_or_else(|| agent.id.clone()),
            seat: agent.role.clone(),
            state: subagent_state(&agent.state),
        });
        let word = subagent_state(&agent.state);
        if word != "running" {
            row.settled.get_or_insert(word);
        }
    }
    // A lane or agent row of the same id keeps its head and state, but a missing transcript path takes the
    // session's file: the chat on screen's own session is also a lane row with no transcript of its own.
    for (session, root) in sessions
        .iter()
        .filter_map(|session| Some((session, session.root.as_ref()?)))
    {
        let row = map.entry(session.id.clone()).or_insert_with(|| Transcript {
            session: true,
            path: root.session_file.as_deref().map(PathBuf::from),
            head: Some(Head {
                name: root.label.clone(),
                seat: String::new(),
                state: if session.state.is_active() { "running" } else { "idle" },
            }),
            ..Transcript::default()
        });
        if let Some(path) = &root.session_file {
            row.path.get_or_insert_with(|| PathBuf::from(path));
        }
    }
    let now = Instant::now();
    for (key, row) in map.iter_mut() {
        if row.settled.is_some() || row.head.as_ref().is_none_or(|head| head.state != "running") {
            continue;
        }
        let held = previous.get(key);
        // The feed gives the wait as a duration by the daemon's clock, so no clock is compared. It
        // is read once: the same wait again is the same snapshot, painted later.
        let requested = row
            .waiting_ms
            .filter(|wait| held.and_then(|row| row.waiting_ms) != Some(*wait))
            .and_then(|wait| now.checked_sub(Duration::from_millis(wait)));
        row.turn_since = requested.or_else(|| held.and_then(|row| row.turn_since)).or(Some(now));
    }
}

fn subagent_state(state: &SubagentState) -> &'static str {
    match state {
        SubagentState::Running => "running",
        SubagentState::Completed => "completed",
        SubagentState::Failed => "failed",
        SubagentState::Cancelled => "cancelled",
    }
}

/// The Agents detail: the tiled lanes, each a read-only chat, and the daemon the sends go through.
pub(crate) struct LaneSessions {
    look: Look,
    /// The theme's texts, set on each tile's chat.
    texts: chat_theme::Look,
    zone: TimestampZone,
    /// The chat's scroll page overlap, set on each tile's chat.
    overlap: usize,
    /// The interrupt key's label, set on each tile's chat.
    interrupt: String,
    /// The newline key's label, passed to the chat painter.
    newline: String,
    /// The send key's label, passed to the chat painter.
    send_key: String,
    /// The scroll keys of the hint row, from the chat's keymap; the back cue is added only when Escape closes the view.
    scroll_hint: String,
    /// The interrupt key's label, the back cue's key.
    back_key: String,
    /// The chat's resolved key bindings, so a tile answers the keys the main chat binds.
    keys: ChatKeys,
    /// Whether `tui.vimMode` is on, so each tile's input takes vim keys.
    vim_mode: bool,
    /// Whether each tile's thinking starts expanded, from `chat.expandThinking`.
    expand_thinking: bool,
    /// Prompts each tile's input history keeps, from `chat.inputHistoryLimit`.
    input_history_limit: usize,
    /// The lanes daemon's socket: lane tiles send and poll here.
    socket: PathBuf,
    /// The root daemon's socket (`daemon.dir`), where a held root session lives: a root tile sends here.
    root_socket: PathBuf,
    /// The sessions archive a transcript file that is not on disk is read from.
    archive: Archive,
    /// The chat settings each tile's paced reveal is built from.
    reveal: ChatSettings,
    /// Whether the chat is static, which shows live reply text as it arrives.
    static_spinner: bool,
    /// The shortest time between two frames while a tile reveals text.
    frame: Duration,
    /// How often the daemon is asked for live state: the interval the main chat publishes a streaming
    /// reply at.
    poll: Duration,
    /// The lanes drawn, in the order added.
    tiles: Vec<Tile>,
    /// The drafts of agents whose tile was discarded, each kept until a tile for that agent is
    /// mounted.
    drafts: Vec<ParkedDraft>,
    /// The tile the keys drive and the composer sends to.
    focus: usize,
    /// Whether the view shows. The tiles stay held when it hides.
    shown: bool,
    /// Whether the panel holds the keys always: true in `frank panel`, false beside a chat.
    standalone: bool,
    /// The next tile view id, handed to the chat transcript cache; ids start at 1.
    next_view: u64,
    /// The paste marker sizes from `tui.pasteMarkerLines` and `tui.pasteMarkerChars`, set on each
    /// tile's input.
    paste_marker_lines: usize,
    paste_marker_chars: usize,
    /// The `@` file completion every tile's popup reads; it holds no slash commands.
    provider: CombinedAutocompleteProvider,
    /// The limits a pasted clipboard image is read with.
    read: ReadToolSettings,
    /// Whether the editor key asked for the focused tile's draft, until `take_edit` takes it.
    edit: bool,
    /// The argument of a `/tab` sent from a root session's composer, until `take_tab` takes it: the label or
    /// session id, empty for a bare `/tab`.
    tab: Option<String>,
    /// The lane of the tile whose composer sent that `/tab`, until `tab_started`, or `untile` of that
    /// tile, clears its draft.
    tab_from: Option<String>,
    /// The tile holding the left button.
    pressed: Option<Press>,
    /// `chat.copyCommand` and `chat.copyOnSelect`.
    copy_command: String,
    copy_on_select: bool,
    /// How long the hint row says a selection was copied, `chat.copyNoticeMs`.
    copy_notice: Duration,
    copy_done: String,
    copy_failed: String,
    /// The view id of the tile being copied from, and where the copy thread sends how it ended: the
    /// instant until which the done text shows, or the error. The thread asks for the frames itself.
    copying: Option<(u64, mpsc::Receiver<Result<Instant, String>>)>,
    /// Until when the hint row shows `copy_done`.
    copied: Option<Instant>,
}

/// A left press a tile holds until the release.
#[derive(Clone, Copy)]
struct Press {
    /// The tile's view id.
    view: u64,
    /// Whether the press started a text selection.
    selecting: bool,
}

/// The sessions archive a transcript file that is not on disk is read from, and how long a read of it
/// waits for the database's lock.
struct Archive {
    location: ArchiveLocation,
    busy_ms: u32,
    /// The clock the archived rows' times are drawn on.
    zone: TimestampZone,
}

/// The archive read for the transcript file `path`, which is not on disk.
struct ArchiveRead {
    path: PathBuf,
    state: ReadState,
}

/// Where an archive read stands.
enum ReadState {
    /// The rows have not come back yet.
    Reading(mpsc::Receiver<Result<Vec<Entry>, String>>),
    /// The archive holds no rows of the file; the no-transcript message says why.
    Empty,
    /// The read failed with this message, at this time; it is read again once `ARCHIVE_RETRY` has passed.
    Failed(String, Instant),
}

/// How long a failed archive read waits before the tile reads the archive again.
const ARCHIVE_RETRY: Duration = Duration::from_secs(5);

impl ArchiveRead {
    /// Whether the read failed long enough ago that the archive is read again.
    fn retry_due(&self) -> bool {
        matches!(&self.state, ReadState::Failed(_, at) if at.elapsed() >= ARCHIVE_RETRY)
    }
}

/// One lane drawn as one tile: its read-only chat, and why it shows no transcript when it has none.
struct Tile {
    /// The newest lane of the revival chain the tile shows: what it draws and sends to.
    lane: String,
    /// The lanes of that chain the tile showed or passed before `lane`, oldest first.
    earlier: Vec<String>,
    /// Whether `lane` is a held root session, which the tile sends to by mail rather than as a lane.
    session: bool,
    /// Added with `t`, so moving through the list beside the chat keeps it.
    pinned: bool,
    /// Shown only because the list's cursor passed its row: dropping it does not count its ending as opened.
    passing: bool,
    /// The view id its chat paints under, for the transcript cache.
    view: u64,
    chat: ChatState,
    /// Why the tile shows no transcript, `None` while a transcript is open.
    message: Option<String>,
    /// The no-transcript message last pushed as a notice row, so each change pushes once.
    noticed: Option<String>,
    /// The archive read for the transcript file the tile shows while that file is not on disk.
    archive_read: Option<ArchiveRead>,
    /// The last send, copy, paste or editor error for this tile, drawn as the chat's hint.
    notice: Option<String>,
    /// What the last paint drew of the transcript.
    viewport: Option<Viewport>,
    /// The tile's column in the last paint.
    column: Rect,
    /// A clicked card to keep in place: its entry index, and the rows between the top of the view
    /// and that entry's first row.
    anchor: Option<(usize, usize)>,
    /// The top row a scrolled-up reader closed the view on, until the reopened view shows it. A
    /// reply in progress is only live rows, which come back after the session file's.
    held: Option<usize>,
    /// The answers of this chat's `@` file scans. One channel per tile: a scan's generation counts
    /// per chat.
    scan: tokio::sync::mpsc::UnboundedReceiver<ScanDone>,
    /// The clipboard read this tile waits for.
    clipboard: Option<std::sync::mpsc::Receiver<Result<Clipboard, String>>>,
    /// The messages sent from this tile that the lane has not taken, oldest first.
    pending: Vec<Pending>,
    /// Its row's `turn_since`, which the busy seconds count from; `None` while it is not running.
    running_since: Option<Instant>,
    /// Whether the lane is streaming reply text now.
    replying: bool,
}

/// One sent message the lane has not taken.
struct Pending {
    text: String,
    /// How many times the session already carried it (`landed`): one more means the lane took this
    /// one.
    seen: usize,
    /// Whether the tile's rows have counted up to `seen`. The send reads the session file, which
    /// they can be behind, and until they catch up a lower count is no compaction.
    caught_up: bool,
    /// Set by the send's thread once `deliver` returns: the lane that took the text.
    outcome: Arc<OnceLock<Result<String, ()>>>,
    /// `outcome` as the last tick read it, so one tick moves the tile and drops rows on one answer.
    answer: Option<Result<String, ()>>,
}

/// How many times `shown` holds `text` as whole lines.
fn whole_lines(shown: &str, text: &str) -> usize {
    shown
        .match_indices(text)
        .filter(|(start, found)| {
            let (before, after) = (&shown[..*start], &shown[start + found.len()..]);
            (before.is_empty() || before.ends_with('\n'))
                && (after.is_empty() || after.starts_with('\n'))
        })
        .count()
}

/// How many times `entries` can show `text` landing: its whole-line occurrences in the user rows. A
/// `/` command lands expanded (`expand_steer`), so for one each user or notice row counts. A
/// revive's brief wraps the text on lines of their own: the daemon's notes, a write lane's
/// `deliverable:` line, keyword instructions and hook context.
fn landed(entries: &[Entry], text: &str) -> usize {
    let command = text.starts_with('/');
    entries
        .iter()
        .map(|entry| match entry {
            Entry::User { .. } | Entry::Notice(_) if command => 1,
            Entry::User { text: shown, .. } => whole_lines(shown, text),
            _ => 0,
        })
        .sum()
}

/// Removes the taken message at `index`. The row that carried it also counts for each later message
/// it holds, so their baselines move past it.
fn take(pending: &mut Vec<Pending>, index: usize) {
    let taken = pending.remove(index);
    for later in &mut pending[index..] {
        let held = if later.text.starts_with('/') {
            usize::from(later.text == taken.text)
        } else {
            whole_lines(&taken.text, &later.text)
        };
        if held > 0 {
            later.seen += held;
            later.caught_up = false;
        }
    }
}

impl Tile {
    /// Whether `lane` names this tile's current lane or an earlier one in its revival chain.
    fn shows(&self, lane: &str) -> bool {
        lineage_shows(&self.lane, &self.earlier, lane)
    }

    /// Moves the tile to `next`, a later lane of its revival chain.
    fn advance(&mut self, next: String) {
        self.earlier.push(std::mem::replace(&mut self.lane, next));
    }

    /// Follows the feed's successor links to the newest lane, at most as many steps as rows.
    fn follow_successors(&mut self, map: &BTreeMap<String, Transcript>) {
        follow_lineage(&mut self.lane, &mut self.earlier, map);
    }

    /// Reads each send's answer, then moves the tile to the head of its chain: the feed's, or a
    /// lane an answer names that the feed does not list yet. It never moves back.
    fn follow_head(&mut self, map: &BTreeMap<String, Transcript>) {
        self.follow_successors(map);
        for index in 0..self.pending.len() {
            let row = &mut self.pending[index];
            if row.answer.is_none() {
                row.answer = row.outcome.get().cloned();
            }
            if let Some(Ok(lane)) = &row.answer
                && *lane != self.lane
                && !self.earlier.contains(lane)
            {
                let lane = lane.clone();
                self.advance(lane);
                self.follow_successors(map);
            }
        }
    }

    /// Drops the pending rows the lane has taken and a failed send's. Once the lane has `settled`,
    /// a message it never took is gone with its chat, so it is handed back as failed.
    fn take_pending(&mut self, settled: bool, elsewhere: bool) {
        if self.pending.is_empty() {
            return;
        }
        if settled {
            self.chat.refresh_read_only();
        }
        let entries = self.chat.drawn_entries();
        let mut index = 0;
        while index < self.pending.len() {
            let row = &self.pending[index];
            let count = landed(entries, &row.text);
            if matches!(row.answer, Some(Err(()))) {
                self.pending.remove(index);
            } else if count > row.seen {
                take(&mut self.pending, index);
            } else if settled
                && matches!(&row.answer, Some(Ok(lane)) if *lane == self.lane || self.earlier.contains(lane))
            {
                let dropped = self.pending.remove(index);
                // Another machine's transcript may be missing or behind, so nothing is claimed.
                if !elsewhere {
                    FAILED
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(Failed {
                            lane: self.lane.clone(),
                            text: Some(dropped.text),
                            message: "the lane settled before taking this message".to_owned(),
                        });
                    want_frame();
                }
            } else {
                // A compaction can drop older rows from the context.
                let row = &mut self.pending[index];
                row.caught_up |= count >= row.seen;
                if row.caught_up {
                    row.seen = row.seen.min(count);
                }
                index += 1;
            }
        }
    }
}

/// A draft set aside with the tile it was typed in, until a tile for that agent is mounted again. Its
/// `lane` and `earlier` are the tile's identity, so it is matched the way `Tile::shows` matches.
struct ParkedDraft {
    /// The whole box, so its paste markers and cursor come back as they were.
    input: InputBuffer,
    lane: String,
    earlier: Vec<String>,
}

impl ParkedDraft {
    fn shows(&self, lane: &str) -> bool {
        lineage_shows(&self.lane, &self.earlier, lane)
    }
}

/// Whether `name` is the lane `lane` or one of the revival lanes `earlier` in its chain.
fn lineage_shows(lane: &str, earlier: &[String], name: &str) -> bool {
    lane == name || earlier.iter().any(|old| old == name)
}

/// Moves `lane` along the feed's successor links to the newest lane, at most as many steps as rows.
fn follow_lineage(
    lane: &mut String,
    earlier: &mut Vec<String>,
    map: &BTreeMap<String, Transcript>,
) {
    for _ in 0..map.len() {
        let Some(next) = map.get(lane.as_str()).and_then(|row| row.successor.clone()) else {
            break;
        };
        earlier.push(std::mem::replace(lane, next));
    }
}

/// Takes a lane only passed over out of `VIEWED` before `publish_viewed` compares, so its ending stays unread and its
/// row stays listed.
fn forget_passing(lane: &str) {
    if let Some(viewed) = VIEWED.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        viewed.remove(lane);
    }
}

/// Sets `tile`'s draft aside in `parked` when it holds one. The box it leaves behind is blank, with the
/// paste marker sizes `paste` names, so the tile can take its next draft.
fn park_draft(parked: &mut Vec<ParkedDraft>, tile: &mut Tile, paste: (usize, usize)) {
    if tile.chat.input.lines().iter().all(String::is_empty) {
        return;
    }
    let mut blank = InputBuffer::new();
    blank.set_paste_marker(paste.0, paste.1);
    let input = std::mem::replace(&mut tile.chat.input, blank);
    parked.push(ParkedDraft {
        input,
        lane: tile.lane.clone(),
        earlier: tile.earlier.clone(),
    });
}

/// Takes the parked draft of `lane`'s agent out of `parked`. The feed's revival links are followed
/// first, so a draft set aside before its agent was revived still finds that agent.
fn claim_draft(parked: &mut Vec<ParkedDraft>, lane: &str) -> Option<ParkedDraft> {
    let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
    let index = parked.iter_mut().position(|draft| {
        follow_lineage(&mut draft.lane, &mut draft.earlier, &map);
        draft.shows(lane)
    })?;
    Some(parked.remove(index))
}

/// Brings a tile's `@` file popup in step with its draft after an edit or cursor move. Only an `@`
/// word opens one, which keeps the slash popup out of the tile.
fn refresh_tile_popup(
    chat: &mut ChatState,
    provider: &CombinedAutocompleteProvider,
    max_visible: usize,
    text_changed: bool,
) {
    chat.with_popup_input(false, |state, buf| {
        let (row, col) = buf.byte_cursor();
        if provider.deferred_suggestions(buf.lines(), row, col).is_some() {
            state.sync_overlay(buf, provider, max_visible, text_changed, false);
        } else if text_changed || state.popup().is_some() {
            state.cancel_scan();
            state.overlay = Overlay::Closed;
        }
    });
}

impl LaneSessions {
    /// The look, prefs and theme text the chat draws with at startup, read from `setup` the way the
    /// chat reads them (`chat::app::startup`). The daemon socket comes from the same settings
    /// `tab_mode` reads. `standalone` is true in `frank panel`, where the panel always holds the
    /// keys.
    pub(crate) fn new(setup: &Setup, standalone: bool) -> Result<Self> {
        let (prefs, _) = ChatPrefs::resolve(
            &setup.app,
            &setup.loaded.settings,
            &setup.agent_dir,
            setup.run_off.themes,
        )?;
        let (mut look, theme) =
            look_map::look_at_startup(&prefs, &setup.app.text_table, &setup.agent_dir)?;
        tile_look(&mut look);
        let tui = setup.loaded.settings.get::<TuiSettings>();
        let daemon = setup.loaded.settings.get::<DaemonSettings>();
        let paths = DaemonPaths::resolve(daemon.lane_daemon_dir(), &setup.agent_dir)
            .context("resolving the daemon directory")?;
        let root_paths = DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)
            .context("resolving the root daemon directory")?;
        let reveal = setup.loaded.settings.get::<ChatSettings>().clone();
        let frame = frame_period(&reveal);
        let cwd = std::env::current_dir()
            .context("reading the working directory")?
            .to_string_lossy()
            .into_owned();
        let provider = file_provider(
            Vec::new(),
            cwd,
            &reveal,
            look.theme.select_fd_missing.clone(),
        );
        let poll = Duration::from_millis(look.theme.spinner_interval_ms.max(1));
        let copy_done = look.theme.copy_selection_done_notice.clone();
        let copy_failed = look.theme.copy_failed_notice.clone();
        let scroll_hint = format!(
            "{} scroll",
            ChatKeys::pair(
                &prefs.keys.label(Action::PanelNextRow),
                &prefs.keys.label(Action::PanelPrevRow),
            ),
        );
        Ok(Self {
            look,
            texts: theme,
            zone: prefs.timestamp_zone,
            overlap: prefs.scroll_page_overlap_rows,
            interrupt: prefs.keys.label(Action::Interrupt),
            newline: prefs.keys.label(Action::Newline),
            send_key: prefs.keys.label(Action::Send),
            scroll_hint,
            back_key: prefs.keys.label(Action::Interrupt),
            keys: prefs.keys,
            vim_mode: prefs.vim_mode,
            expand_thinking: prefs.expand_thinking,
            input_history_limit: prefs.input_history_limit,
            socket: paths.socket(),
            root_socket: root_paths.socket(),
            archive: Archive {
                location: setup.sessions_archive_location(),
                busy_ms: setup
                    .loaded
                    .settings
                    .get::<SessionSearchSettings>()
                    .archive_read_busy_timeout_ms,
                zone: prefs.timestamp_zone,
            },
            reveal,
            static_spinner: prefs.static_spinner,
            frame,
            poll,
            tiles: Vec::new(),
            drafts: Vec::new(),
            focus: 0,
            shown: false,
            standalone,
            next_view: 1,
            paste_marker_lines: tui.paste_marker_lines,
            paste_marker_chars: tui.paste_marker_chars,
            provider,
            read: prefs.read,
            edit: false,
            tab: None,
            tab_from: None,
            pressed: None,
            copy_command: prefs.copy_command,
            copy_on_select: prefs.copy_on_select,
            copy_notice: Duration::from_millis(prefs.copy_notice_ms),
            copy_done,
            copy_failed,
            copying: None,
            copied: None,
        })
    }

    /// Takes the look `set_look` left, for the view and each tile's chat. The reader's thinking
    /// toggle stays, as do each tile's scroll place and draft.
    fn take_look(&mut self) {
        let Some((mut look, texts)) =
            NEW_LOOK.lock().unwrap_or_else(PoisonError::into_inner).take()
        else {
            return;
        };
        tile_look(&mut look);
        look.hide_thinking = self.look.hide_thinking;
        self.copy_done.clone_from(&look.theme.copy_selection_done_notice);
        self.copy_failed.clone_from(&look.theme.copy_failed_notice);
        for tile in &mut self.tiles {
            tile.chat.set_texts(texts.clone());
        }
        self.look = look;
        self.texts = texts;
    }

    /// An empty chat that draws rows with the view's texts.
    fn blank_chat(&self) -> ChatState {
        let mut chat = ChatState::new(
            self.zone,
            String::new(),
            self.overlap,
            self.interrupt.clone(),
        );
        chat.set_texts(self.texts.clone());
        chat
    }

    /// The session file `tile` shows, as it is now, read into a chat of its own so the tile's live
    /// rows stay; `None` when it has none or it cannot be read.
    fn session_now(&self, tile: &Tile) -> Option<ChatState> {
        let path = tile.chat.read_only_path()?.to_path_buf();
        let mut chat = self.blank_chat();
        chat.open_read_only(path, child_mark(&tile.lane)).ok()?;
        Some(chat)
    }

    /// Drops a tile no longer shown: its draft is set aside with its agent, not lost.
    fn drop_tile(&mut self, mut tile: Tile) {
        park_draft(&mut self.drafts, &mut tile, (self.paste_marker_lines, self.paste_marker_chars));
        if tile.passing {
            forget_passing(&tile.lane);
        }
        transcript::drop_view(tile.view);
    }

    /// A tile for `lane`, its chat showing the lane's session read-only.
    fn tile_for(&mut self, lane: &str) -> Tile {
        let view = self.next_view;
        self.next_view += 1;
        // A draft set aside for this agent comes back with its tile, which takes the agent's lane chain.
        let (lane, earlier, draft) = match claim_draft(&mut self.drafts, lane) {
            Some(parked) => (parked.lane, parked.earlier, Some(parked.input)),
            None => (lane.to_owned(), Vec::new(), None),
        };
        let mut chat = self.blank_chat();
        chat.input.set_paste_marker(self.paste_marker_lines, self.paste_marker_chars);
        if let Some(input) = draft {
            chat.input = input;
        }
        chat.input_history_limit = self.input_history_limit;
        chat.expanded_thinking = self.expand_thinking;
        if let Some(buffer) = paced_reveal(&self.reveal, self.static_spinner) {
            chat.pace_live(buffer);
        }
        let (scan_sink, scan) = tokio::sync::mpsc::unbounded_channel();
        chat.set_scan_sink(scan_sink);
        let session = TRANSCRIPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&lane)
            .is_some_and(|row| row.session);
        let mut tile = Tile {
            lane,
            earlier,
            session,
            pinned: false,
            passing: false,
            view,
            chat,
            message: None,
            noticed: None,
            archive_read: None,
            notice: None,
            viewport: None,
            column: Rect::default(),
            anchor: None,
            held: None,
            scan,
            clipboard: None,
            pending: Vec::new(),
            running_since: None,
            replying: false,
        };
        tile.message = attach(&mut tile, &self.archive, &self.texts);
        tile
    }

    /// Whether Escape in this tile's composer goes to a visible list or a Vim draft, not to closing the view. The same
    /// order `key` uses: a list on screen takes it first, and a Vim draft keeps it while the composer is not empty.
    fn escape_takes(&self, tile: &Tile) -> bool {
        let draft = tile.chat.input.lines().iter().any(|line| !line.is_empty());
        let vim = tile.chat.input.vim_view();
        let vim_takes = vim.mode != frank_tui_chat::chat::vim::VimMode::Normal || !vim.pending.is_empty();
        matches!(tile.chat.overlay, Overlay::Complete { .. }) || (self.vim_mode && draft && vim_takes)
    }

    /// Whether the lane composer holds the keys, rather than the main chat or the split Agents tree.
    fn holds_keys(&self) -> bool {
        (self.standalone || frank_sidebar::focused())
            && !frank_sidebar::lane_detail::agents_tree_focused()
    }

    /// Publishes the tiled lanes to `VIEWED` so only their streams are kept; `None` while hidden. A finished
    /// lane that leaves the view goes to `OPENED`; one still running when it leaves has shown no ending yet.
    /// Starts the live state poll when the view shows and none runs.
    fn publish_viewed(&self) {
        let lanes: Option<BTreeSet<String>> = self
            .shown
            .then(|| self.tiles.iter().map(|tile| tile.lane.clone()).collect());
        // Written before `LIVE` is taken, so a view reopened as the poll ends always has a poller.
        let before = std::mem::replace(
            &mut *VIEWED.lock().unwrap_or_else(PoisonError::into_inner),
            lanes.clone(),
        );
        let mut closed = before.unwrap_or_default();
        closed.retain(|lane| !lanes.as_ref().is_some_and(|shown| shown.contains(lane)));
        if !closed.is_empty() {
            let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
            let keys: Vec<String> = closed
                .iter()
                .filter(|lane| map.get(*lane).is_some_and(|row| row.settled.is_some()))
                .map(|lane| {
                    let run = map.get(lane).and_then(|row| row.run);
                    frank_panel_wire::listed::opened_key(lane, run)
                })
                .collect();
            drop(map);
            OPENED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(keys);
        }
        let session = self
            .shown
            .then(|| self.tiles.get(self.focus))
            .flatten()
            .filter(|tile| tile.session)
            .map(|tile| tile.lane.clone());
        *VIEWED_SESSION.lock().unwrap_or_else(PoisonError::into_inner) = session;
        publish_feed_lanes();
        if !self.shown {
            return;
        }
        let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if live.polling {
            return;
        }
        live.polling = true;
        let socket = self.socket.clone();
        let period = self.poll;
        std::thread::spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(poll_live(socket, period)),
                // The next time the view is published it starts the poll again.
                Err(_) => LIVE.lock().unwrap_or_else(PoisonError::into_inner).polling = false,
            }
        });
    }

    /// Brings the focused tile's `@` popup in step with its draft.
    fn refresh_popup(&mut self, text_changed: bool) {
        refresh_tile_popup(
            &mut self.tiles[self.focus].chat,
            &self.provider,
            self.look.select_max_visible,
            text_changed,
        );
    }

    /// Reads the clipboard for the focused tile on a thread of its own; `settle_composer` pastes it
    /// when it arrives. One read at a time.
    fn start_paste(&mut self) {
        let tile = &mut self.tiles[self.focus];
        if tile.clipboard.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        tile.clipboard = Some(rx);
        let limits = self.read.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_clipboard(&limits));
        });
        want_frame();
    }

    /// Takes every tile's finished file scan and clipboard read. True while a tile still waits for
    /// one, so the panel keeps painting; what arrived shows in this paint, which draws after `tick`.
    fn settle_composer(&mut self) -> bool {
        let max_visible = self.look.select_max_visible;
        let mut pending = false;
        for tile in &mut self.tiles {
            while let Ok(done) = tile.scan.try_recv() {
                tile.chat.finish_scan(done, max_visible);
            }
            match tile.clipboard.as_ref().map(std::sync::mpsc::Receiver::try_recv) {
                None | Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {}
                Some(received) => {
                    tile.clipboard = None;
                    match received {
                        Ok(Ok(Clipboard::Text(text))) => {
                            tile.chat.input.insert_paste(&text);
                            refresh_tile_popup(&mut tile.chat, &self.provider, max_visible, true);
                        }
                        Ok(Ok(Clipboard::Image(_))) => tile.notice = Some(IMAGE_NOTICE.to_owned()),
                        Ok(Err(error)) => tile.notice = Some(error),
                        // The read thread ended without an answer: nothing to paste.
                        Err(_) => {}
                    }
                }
            }
            pending |= tile.clipboard.is_some()
                || matches!(tile.chat.overlay, Overlay::Scanning { .. });
        }
        pending
    }

    /// Sends the focused tile's draft to its lane. The send runs on a thread of its own, so the
    /// panel never waits on the daemon.
    fn send(&mut self) {
        let focus = self.focus;
        let tile = &mut self.tiles[focus];
        tile.chat.input.remember(self.input_history_limit);
        let text = tile.chat.input.take();
        tile.notice = None;
        // The tile's rows lag the file, so a row written before this send could count as it.
        let now = self.session_now(&self.tiles[focus]);
        let tile = &mut self.tiles[focus];
        let cached = tile.chat.drawn_entries();
        let entries = now.as_ref().map_or(cached, ChatState::drawn_entries);
        // What the file already shows landed is taken now, or its bump would count it twice.
        let mut index = 0;
        while index < tile.pending.len() {
            if landed(entries, &tile.pending[index].text) > tile.pending[index].seen {
                take(&mut tile.pending, index);
            } else {
                index += 1;
            }
        }
        let seen = landed(entries, &text);
        let caught_up = landed(cached, &text) >= seen;
        let lane = tile.lane.clone();
        let session = tile.session;
        let socket = if session {
            self.root_socket.clone()
        } else {
            self.socket.clone()
        };
        let outcome = Arc::new(OnceLock::new());
        tile.pending.push(Pending {
            text: text.clone(),
            seen,
            caught_up,
            outcome: Arc::clone(&outcome),
            answer: None,
        });
        std::thread::spawn(move || {
            let sent = if session {
                send_to_session(&socket, &lane, &text)
            } else {
                deliver(&socket, &lane, &text)
            };
            let _ = outcome.set(sent.as_ref().map(|(took, _)| took.clone()).map_err(|_| ()));
            let told = match sent {
                Ok((_, warnings)) if warnings.is_empty() => None,
                Ok((_, warnings)) => Some((None, warnings.join("; "))),
                Err(error) => Some((Some(text), error.to_string())),
            };
            if let Some((text, message)) = told {
                FAILED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(Failed { lane, text, message });
            }
            want_frame();
        });
    }

    /// A press and release on one spot of tile `index`: a row naming a lane opens that lane, and a
    /// row of a tool card opens or folds the tile's tool bodies, keeping the card where it is.
    fn click(&mut self, index: usize, mouse: &MouseEvent) {
        let tile = &mut self.tiles[index];
        let Some(viewport) = tile.viewport.as_ref() else {
            return;
        };
        let child = viewport.target_at(mouse.column, mouse.row).filter(|id| {
            TRANSCRIPTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&**id)
        });
        if let Some(id) = child {
            frank_sidebar::select_agent_lane(&id);
            self.open(&id);
            return;
        }
        let Some(at) = viewport.point_at(mouse.column, mouse.row) else {
            return;
        };
        // The gap between two entries belongs to neither.
        if viewport.maps[at.row - viewport.top] == RowMap::BLANK {
            return;
        }
        let Some(entry) = viewport.tops.partition_point(|top| *top <= at.row).checked_sub(1) else {
            return;
        };
        if !matches!(tile.chat.drawn_entries().get(entry), Some(Entry::Tool(_))) {
            return;
        }
        tile.anchor = Some((entry, viewport.tops[entry].saturating_sub(viewport.top)));
        tile.chat.toggle_bodies_expanded();
        want_frame();
    }

    /// Copies the text tile `index`'s selection covers, on a thread of its own.
    fn copy_selection(&mut self, index: usize) {
        let tile = &self.tiles[index];
        let Some(viewport) = tile.viewport.as_ref() else {
            return;
        };
        let Some(text) = slash::selected_text(
            &tile.chat,
            viewport,
            tile.view,
            &self.look,
            None,
            first_user(tile.chat.drawn_entries()),
        ) else {
            return;
        };
        let command = self.copy_command.clone();
        let notice = self.copy_notice;
        let (sender, done) = mpsc::channel();
        self.copying = Some((tile.view, done));
        std::thread::spawn(move || {
            let result = to_clipboard(&text, &command).map(|()| Instant::now() + notice);
            let shown = result.as_ref().ok().copied().filter(|_| !notice.is_zero());
            // Sent before the frame is asked for, so the paint that follows finds it. A newer copy
            // drops this one's receiver.
            if sender.send(result).is_err() {
                return;
            }
            want_frame();
            if let Some(until) = shown {
                std::thread::sleep(until.saturating_duration_since(Instant::now()));
                want_frame();
            }
        });
    }

    /// Reports how a copy ended, and drops the done text once its time has passed.
    fn finish_copy(&mut self) {
        if self.copied.is_some_and(|until| until <= Instant::now()) {
            self.copied = None;
        }
        let Some((view, done)) = &self.copying else {
            return;
        };
        let view = *view;
        let result = match done.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            // The copy thread panicked; the panic hook reported it.
            Err(TryRecvError::Disconnected) => {
                self.copying = None;
                return;
            }
        };
        self.copying = None;
        match result {
            Ok(until) => self.copied = (until > Instant::now()).then_some(until),
            Err(reason) => {
                if let Some(tile) = self.tiles.iter_mut().find(|tile| tile.view == view) {
                    tile.notice = Some(fill(&self.copy_failed, &[("error", &reason)]));
                }
            }
        }
    }
}

/// The label of a tile's first user row, which holds the brief.
fn first_user(entries: &[Entry]) -> transcript::UserLabel<'static> {
    entries
        .iter()
        .position(|entry| matches!(entry, Entry::User { .. }))
        .map(|index| (index, "brief"))
}

/// Keeps what a paint drew of `tile` for the mouse. A selection from another row layout is dropped,
/// and a clicked card's view is put back where the card was.
fn painted(tile: &mut Tile, column: Rect, viewport: Option<Viewport>) {
    tile.column = column;
    // A paint that left the view detached had every row the held position needs.
    if viewport.is_some() && !tile.chat.scroll.is_following() {
        tile.held = None;
    }
    if let Some(view) = &viewport {
        if tile
            .chat
            .selection
            .is_some_and(|selection| selection.generation != view.generation)
        {
            tile.chat.selection = None;
        }
        if let Some((entry, rows)) = tile.anchor.take()
            && let Some(top) = view.tops.get(entry)
        {
            tile.chat.scroll.set_offset(top.saturating_sub(rows));
            want_frame();
        }
    }
    tile.viewport = viewport;
}

/// The transcript file the feed names for `lane`'s Agents row.
fn transcript_path(lane: &str) -> Option<PathBuf> {
    TRANSCRIPTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(lane)
        .and_then(|row| row.path.clone())
}

/// Whether the feed names `lane` as running on another machine.
fn runs_elsewhere(lane: &str) -> bool {
    TRANSCRIPTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(lane)
        .is_some_and(Transcript::elsewhere)
}

/// What marks a chat as showing `lane`'s session.
fn child_mark(lane: &str) -> ChildMark {
    ChildMark {
        label: lane.to_owned(),
        lane: Some(lane.to_owned()),
        seat: None,
        parent: "root".to_owned(),
    }
}

/// Shows `tile`'s lane session read-only in its chat, dropping the view's cached rows when the transcript
/// opens. Returns the message to show as a notice when the lane has no transcript to show.
fn attach(tile: &mut Tile, archive: &Archive, texts: &chat_theme::Look) -> Option<String> {
    tile.chat.close_read_only();
    match transcript_path(&tile.lane) {
        // The row names the file before the lane writes its first line.
        Some(path)
            if frank_session::session::store_caps::resolve_transcript(&path).is_none()
                && matches!(path.try_exists(), Ok(false)) =>
        {
            // A transcript moved to a far copy names it, with the command that brings it back.
            match frank_session::session::transcript_offload::refuse_moved(&path) {
                Err(error) => Some(format!("{error:#}")),
                Ok(()) => show_archived(tile, path, archive, texts),
            }
        }
        Some(path) => {
            tile.archive_read = None;
            match tile.chat.open_read_only(path, child_mark(&tile.lane)) {
                Ok(()) => {
                    transcript::drop_view(tile.view);
                    None
                }
                Err(error) => Some(format!("cannot open transcript: {error}")),
            }
        }
        None => {
            tile.archive_read = None;
            if runs_elsewhere(&tile.lane) {
                Some(
                    "this daemon holds no transcript for a lane another machine runs; Frank copies one here only for a lane this daemon spawned (a mirror), so opening this one needs that copy"
                        .to_owned(),
                )
            } else {
                Some(missing_transcript_message(&tile.lane))
            }
        }
    }
}

/// The message for a transcript file that is not on disk. The archive's rows of the file are read on a
/// thread of their own and drawn read-only once they arrive; until then the tile shows a loading notice.
/// A file the archive holds no rows of shows the no-transcript message, and a failed read shows its
/// error. A read is asked again only when the tile's file changes, so a settled read costs no query on
/// each tick.
fn show_archived(
    tile: &mut Tile,
    path: PathBuf,
    archive: &Archive,
    texts: &chat_theme::Look,
) -> Option<String> {
    let mut read = match tile.archive_read.take() {
        Some(read) if read.path == path && !read.retry_due() => read,
        _ => ArchiveRead {
            state: ReadState::Reading(read_rows(archive, texts, &path)),
            path,
        },
    };
    let next = match &read.state {
        ReadState::Reading(answer) => match answer.try_recv() {
            Ok(Ok(entries)) if entries.is_empty() => Some(ReadState::Empty),
            Ok(Ok(entries)) => {
                tile.chat
                    .open_archived_read_only(read.path.clone(), child_mark(&tile.lane), entries);
                transcript::drop_view(tile.view);
                return None;
            }
            Ok(Err(error)) => {
                retry_archive_later();
                Some(ReadState::Failed(error, Instant::now()))
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                retry_archive_later();
                Some(ReadState::Failed(
                    "the archive read ended without an answer".to_owned(),
                    Instant::now(),
                ))
            }
        },
        ReadState::Empty | ReadState::Failed(..) => None,
    };
    if let Some(next) = next {
        read.state = next;
    }
    let message = match &read.state {
        ReadState::Reading(_) => LOADING_TRANSCRIPT.to_owned(),
        ReadState::Empty => missing_transcript_message(&tile.lane),
        ReadState::Failed(error, _) => error.clone(),
    };
    tile.archive_read = Some(read);
    Some(message)
}

/// Whether a tile shows archived rows (a read-only view with no session id) while its transcript file
/// is now readable on disk, such as its `.zst` sibling, so the tile must open the file.
fn archived_file_restored(tile: &Tile) -> bool {
    tile.chat.read_only_path().is_some()
        && tile.chat.read_only_session().is_none()
        && transcript_path(&tile.lane)
            .is_some_and(|path| frank_session::session::store_caps::resolve_transcript(&path).is_some())
}

/// Opens the restored file in place of the archived rows. A file that does not open keeps the archived
/// rows on screen, since `open_read_only` fails before it changes the chat.
fn reopen_restored(tile: &mut Tile) {
    if let Some(path) = transcript_path(&tile.lane)
        && tile.chat.open_read_only(path, child_mark(&tile.lane)).is_ok()
    {
        transcript::drop_view(tile.view);
    }
}

/// Asks for a frame once a failed archive read may be read again, so a quiet chat retries it.
fn retry_archive_later() {
    std::thread::spawn(|| {
        std::thread::sleep(ARCHIVE_RETRY);
        want_frame();
    });
}

/// Reads the archive's rows of the session file `path` on a thread of its own, so the panel never waits
/// on the database. The answer comes back on the returned channel: the rows, or the error the read failed
/// with. A missing archive holds no rows.
fn read_rows(
    archive: &Archive,
    texts: &chat_theme::Look,
    path: &Path,
) -> mpsc::Receiver<Result<Vec<Entry>, String>> {
    let (tx, rx) = mpsc::channel();
    let location = archive.location.clone();
    let busy_ms = archive.busy_ms;
    let zone = archive.zone;
    let texts = texts.clone();
    let file = path.to_string_lossy().into_owned();
    std::thread::spawn(move || {
        let rows = (|| -> Result<Vec<SessionRow>> {
            let db = location.path()?;
            if !db.exists() {
                return Ok(Vec::new());
            }
            let conn = session_archive::open_read_only_at(&db, busy_ms)?;
            let mut rows = session_archive::session_rows(&conn, &file)?;
            // A transcript the archive first indexed while compressed is filed under its `.zst` name.
            if rows.is_empty() && !file.ends_with(".zst") {
                rows = session_archive::session_rows(&conn, &format!("{file}.zst"))?;
            }
            Ok(rows)
        })();
        // The rows become chat entries here, so the UI thread only attaches them.
        let entries = rows.map(|rows| ChatState::archive_entries(zone, &texts, &rows));
        let _ = tx.send(entries.map_err(|error| format!("{error:#}")));
        // The tile paints only when a frame is asked for; a quiet docked chat would not see the rows.
        want_frame();
    });
    rx
}

/// Why `lane` shows no transcript: a lane that is still running has not written one; a settled lane
/// names its state and the cause its row carries, so a refused or failed lane reads its own error
/// instead of a promise the lane will write one.
fn missing_transcript_message(lane: &str) -> String {
    let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
    let row = map.get(lane);
    match row.and_then(|row| row.settled) {
        Some(word) => match row.and_then(|row| row.error.clone()) {
            Some(error) => format!("this lane settled {word} without a transcript: {error}"),
            None => format!("this lane settled {word} without a transcript"),
        },
        _ if row.is_some_and(|row| row.session) => "this chat has no transcript yet".to_owned(),
        _ if row.is_some_and(|row| row.head.as_ref().is_some_and(|head| head.state == "running")) => {
            "this lane is waiting to start: it has not written its transcript yet".to_owned()
        }
        _ => "this lane has no transcript yet".to_owned(),
    }
}

/// The newest lane of `lane`'s chain of revivals: the one no later lane resumes. The daemon refuses a
/// revive of a lane that has a successor (`successor_anywhere`), so a send goes to the chain's head.
fn chain_head<'a>(rows: &'a [LaneRow], lane: &str) -> Option<&'a LaneRow> {
    let mut head = rows.iter().find(|row| row.lane == lane)?;
    while let Some(next) = rows
        .iter()
        .find(|row| row.revived_from.as_deref() == Some(head.lane.as_str()))
    {
        head = next;
    }
    Some(head)
}

/// Sends `text` to `lane` the way `write agent://<id>` does: a running lane takes it as a steer, and a
/// finished one is revived from its session file with `text` as its new brief, the spawn `frank lane
/// revive` sends. The connection is the panel's own, opened on the send's thread. Returns the lane
/// that took the text, the one steered or the revival, and the warnings the revival's spawn sent.
fn deliver(socket: &Path, lane: &str, text: &str) -> Result<(String, Vec<String>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome: Result<(String, Vec<String>)> = runtime.block_on(async {
        let mut client = UnixClient::connect(socket).await?;
        let rows = client.lanes().await?;
        let row = chain_head(&rows, lane)
            .with_context(|| format!("lane {lane} is not listed by the daemon"))?;
        if row.state == LaneState::Running {
            client.lane_send(&row.lane, text).await?;
            return Ok((row.lane.clone(), Vec::new()));
        }
        let transcript = row.transcript.clone().with_context(|| {
            format!(
                "lane {} has no transcript: its chat was not built",
                row.lane
            )
        })?;
        let cwd = std::env::current_dir()?;
        let reply = client.call(revive_op(row, transcript, cwd, text, false, None, None)).await?;
        let ServerMsg::LaneSpawned { lane: revived, warnings, .. } = reply else {
            bail!("the daemon did not revive {}", row.lane);
        };
        Ok((revived.lane, warnings))
    });
    outcome
}

/// Sends `text` to the held root session `session` the way `frank msg <session>` does: the daemon's
/// mail path hands it to the session, where a turn running or queued takes it as a steer and an idle
/// session starts a turn. The session is never opened or copied. Returns the session the daemon
/// delivered to, with no warnings.
fn send_to_session(socket: &Path, session: &str, text: &str) -> Result<(String, Vec<String>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome: Result<(String, Vec<String>)> = runtime.block_on(async {
        let mut client = UnixClient::connect(socket).await?;
        let reply = client
            .call(Op::Msg(Msg {
                to: session.to_owned(),
                text: text.to_owned(),
                urgent: false,
                lane: None,
                cwd: None,
            }))
            .await?;
        let receipts = match reply {
            ServerMsg::Receipts { receipts, .. } => receipts,
            ServerMsg::Error { message, .. } => bail!("{message}"),
            _ => bail!("the daemon sent an unexpected reply to the message"),
        };
        let Some(receipt) = receipts.into_iter().next() else {
            bail!("the daemon gave no receipt for {session}");
        };
        if !receipt.delivered {
            bail!("{}", receipt.reason.unwrap_or_else(|| format!("{session} did not take the message")));
        }
        Ok((receipt.to, Vec::new()))
    });
    outcome
}

impl AgentDetail for LaneSessions {
    fn open(&mut self, lane: &str) {
        // A row can return focus to a visible tile. Otherwise the view starts over with a fresh tile for
        // `lane`, which takes back that agent's draft when one was set aside.
        let kept = if !self.shown {
            None
        } else if self.tiles[self.focus].shows(lane) {
            Some(self.focus)
        } else {
            self.tiles.iter().position(|tile| tile.shows(lane))
        };
        let tile = kept.map(|index| self.tiles.remove(index));
        for tile in std::mem::take(&mut self.tiles) {
            self.drop_tile(tile);
        }
        let mut tile = tile.unwrap_or_else(|| self.tile_for(lane));
        tile.passing = false;
        self.tiles.push(tile);
        self.focus = 0;
        self.shown = true;
        self.publish_viewed();
    }

    fn peek(&mut self, lane: &str, passing: bool) {
        let mut index = 0;
        while index < self.tiles.len() {
            if self.tiles[index].pinned || self.tiles[index].shows(lane) {
                index += 1;
                continue;
            }
            let tile = self.tiles.remove(index);
            self.drop_tile(tile);
        }
        self.focus = match self.tiles.iter().position(|tile| tile.shows(lane)) {
            Some(index) => {
                self.tiles[index].passing &= passing;
                index
            }
            None => {
                let mut tile = self.tile_for(lane);
                tile.passing = passing;
                self.tiles.push(tile);
                self.tiles.len() - 1
            }
        };
        self.pressed = None;
        self.shown = true;
        self.publish_viewed();
    }

    fn tile(&mut self, lane: &str) {
        match self.tiles.iter().position(|tile| tile.shows(lane)) {
            Some(index) => self.focus = index,
            None => {
                let tile = self.tile_for(lane);
                self.tiles.push(tile);
                self.focus = self.tiles.len() - 1;
            }
        }
        self.tiles[self.focus].pinned = true;
        self.tiles[self.focus].passing = false;
        self.shown = true;
        self.publish_viewed();
    }

    fn untile(&mut self, lane: &str) {
        let Some(index) = self.tiles.iter().position(|tile| tile.shows(lane)) else {
            return;
        };
        let mut tile = self.tiles.remove(index);
        // A composer `/tab` that started has sent its draft. `tab_started` clears it, but runs only while the
        // view is open, and this may be the view's last tile, so the draft is dropped here instead.
        if self.tab_from.as_deref() == Some(tile.lane.as_str()) {
            self.tab_from = None;
        } else {
            park_draft(
                &mut self.drafts,
                &mut tile,
                (self.paste_marker_lines, self.paste_marker_chars),
            );
        }
        transcript::drop_view(tile.view);
        if index < self.focus {
            self.focus -= 1;
        }
        self.focus = self.focus.min(self.tiles.len().saturating_sub(1));
        self.pressed = None;
        if self.tiles.is_empty() {
            self.shown = false;
        }
        self.publish_viewed();
    }

    fn close(&mut self) {
        // The panel calls this on every paint while something else covers the view, and what follows
        // reads each tile's session file, so it runs only as the view goes from shown to hidden.
        if !self.shown {
            return;
        }
        self.shown = false;
        self.pressed = None;
        for tile in &mut self.tiles {
            // A hidden view is sent no live state, so a kept tile would settle its partial reply on
            // the next tick and then take the whole reply again. It reads its session anew instead.
            // Opening the file pins the end, so `tick` puts a reader who scrolled up back on their
            // row. One still held was never shown, so it outlasts what the scroll says now.
            let follow = tile.chat.scroll.is_following();
            let offset = tile.chat.scroll.offset();
            tile.held = tile.held.or((!follow).then_some(offset));
            tile.message = attach(tile, &self.archive, &self.texts);
            tile.notice = None;
            tile.chat.selection = None;
            // The tile keeps its draft: it owns the draft until the tile is discarded. A read still pending
            // is dropped, so its text never lands in that draft, because `settle_composer` runs only while
            // the view shows.
            tile.clipboard = None;
            // The popup closes with the view. The draft stays in the box, so re-syncing the popup to it
            // would reopen a popup the view just hid.
            tile.chat.cancel_scan();
            tile.chat.overlay = Overlay::Closed;
        }
        for tile in self.tiles.iter().filter(|tile| tile.passing) {
            forget_passing(&tile.lane);
        }
        self.publish_viewed();
    }

    fn is_open(&self) -> bool {
        self.shown
    }

    fn paste(&mut self, text: &str) {
        let focus = self.focus;
        self.tiles[focus].chat.input.insert_paste(text);
        self.refresh_popup(true);
    }

    fn take_edit(&mut self) -> Option<String> {
        std::mem::take(&mut self.edit).then(|| self.tiles[self.focus].chat.input.expanded())
    }

    fn take_tab(&mut self) -> Option<String> {
        self.tab.take()
    }

    fn tab_started(&mut self, started: bool) {
        // `untile` may move the focus onto a neighbour, so the draft cleared is the sender's, by lane.
        let from = self.tab_from.take();
        if started
            && let Some(index) = self.tiles.iter().position(|tile| Some(&tile.lane) == from.as_ref())
        {
            self.tiles[index].chat.input.take();
            self.refresh_popup(true);
        }
    }

    fn edited(&mut self, edited: Result<String, String>) {
        let tile = &mut self.tiles[self.focus];
        match edited {
            Ok(body) => {
                tile.chat.input.take();
                tile.chat.input.insert_text(&body);
                self.refresh_popup(true);
            }
            Err(line) => tile.notice = Some(line),
        }
    }

    fn key(&mut self, key: &KeyEvent) -> bool {
        let focus = self.focus;
        // A reader who presses a key wins over a held position; a key that closes the view or is
        // left to the panel puts it back.
        let held = self.tiles[focus].held.take();
        let vim_mode = self.vim_mode;
        let id = key_id(key);
        let id = id.as_deref();
        // The order of the main composer: paste, then the open popup, then vim.
        if matches!(id, Some("ctrl+v" | "alt+v")) {
            self.start_paste();
            return true;
        }
        // Only what is on screen takes Escape from the view. A file scan still running has drawn no
        // list, so it stops here and the key goes on.
        let back = self.keys.matches(Action::Interrupt, id);
        if back {
            self.tiles[focus].chat.cancel_scan();
        }
        let popped = id.and_then(|name| {
            self.tiles[focus].chat.with_popup_input(false, |state, buf| {
                popup_key(state, buf, &self.keys, &self.provider, name, false)
            })
        });
        match popped {
            // The popup closed and Enter goes on to send.
            Some(Flow::Send) => {}
            Some(_) => return true,
            None => {
                // Vim keeps Escape for a draft. An empty composer has nothing for Normal mode to edit.
                let empty = self.tiles[focus].chat.input.lines().iter().all(String::is_empty);
                if !(back && empty) && keys::vim_key(vim_mode, &mut self.tiles[focus].chat.input, key) {
                    self.refresh_popup(false);
                    return true;
                }
            }
        }
        if self.tiles.len() > 1 {
            if key.code == KeyCode::Tab {
                self.focus = (focus + 1) % self.tiles.len();
                self.publish_viewed();
                return true;
            }
            if key.code == KeyCode::BackTab {
                self.focus = (focus + self.tiles.len() - 1) % self.tiles.len();
                self.publish_viewed();
                return true;
            }
        }
        let bindings = &self.keys;
        if bindings.matches(Action::Editor, id) {
            self.edit = true;
            return true;
        }
        // Tab in an `@` word reopens a file popup Escape closed. Several tiles took Tab above.
        if id == Some("tab") {
            let max_visible = self.look.select_max_visible;
            let reopened = self.tiles[focus].chat.with_popup_input(false, |state, buf| {
                let (row, col) = buf.byte_cursor();
                let at_word = self
                    .provider
                    .deferred_suggestions(buf.lines(), row, col)
                    .is_some();
                if at_word {
                    state.reopen_overlay(buf, &self.provider, max_visible, false);
                }
                at_word
            });
            if reopened {
                return true;
            }
        }
        if bindings.matches(Action::Send, id)
            || bindings.matches(Action::Steer, id)
            || bindings.matches(Action::FollowUp, id)
        {
            if self.tiles[focus].chat.input.lines().iter().all(String::is_empty) {
                if bindings.matches(Action::Send, id) {
                    self.tiles[focus].held = held;
                    self.close();
                }
                return true;
            }
            // `/tab [label or session id]` in a root session's composer runs the opener the main input's `/tab` runs.
            // The panel alone has no chat to open it, so it says what to type. The draft stays until a tab starts.
            let text = self.tiles[focus].chat.input.expanded();
            if self.tiles[focus].session
                && let Some((crate::commands::entries::Command::Tab, rest)) =
                    crate::commands::entries::parse(text.trim())
            {
                if self.standalone {
                    let target = if rest.is_empty() {
                        self.tiles[focus].lane.clone()
                    } else {
                        rest.to_owned()
                    };
                    self.tiles[focus].notice = Some(format!("run `frank --session {target}` in a terminal to open it"));
                } else {
                    self.tab = Some(rest.to_owned());
                    self.tab_from = Some(self.tiles[focus].lane.clone());
                }
                return true;
            }
            self.send();
            self.refresh_popup(true);
            return true;
        }
        if bindings.matches(Action::Quit, id)
            && !self.tiles[focus].chat.input.expanded().is_empty()
        {
            let limit = self.input_history_limit;
            self.tiles[focus].chat.input.remember(limit);
            self.tiles[focus].chat.input.take();
            self.refresh_popup(true);
            return true;
        }
        if bindings.matches(Action::ToggleThinking, id) {
            self.look.hide_thinking = !self.look.hide_thinking;
            return true;
        }
        if bindings.matches(Action::CopySelection, id) && self.tiles[focus].chat.selection.is_some() {
            self.copy_selection(focus);
            return true;
        }
        match keys::view_key(&mut self.tiles[focus].chat, &self.keys, key) {
            Some(ViewKey::Edited(changed)) => {
                self.refresh_popup(changed);
                true
            }
            Some(ViewKey::Scrolled | ViewKey::Moved) => true,
            // Beside a chat, `lane_view_key` acts on the keys left here and gives the input its keys back.
            None if !self.standalone => {
                self.tiles[focus].held = held;
                false
            }
            None if bindings.matches(Action::Interrupt, id) => {
                self.tiles[focus].held = held;
                // On Home with the split painted and the chat half focused, Esc moves focus to the AGENTS list and the chat stays open.
                if frank_sidebar::focus_agents_list_from_chat() {
                    return true;
                }
                self.close();
                true
            }
            None if bindings.matches(Action::PanelNextRow, id) => {
                self.wheel(false, 1);
                true
            }
            None if bindings.matches(Action::PanelPrevRow, id) => {
                self.wheel(true, 1);
                true
            }
            None => false,
        }
    }

    fn wheel(&mut self, up: bool, rows: usize) {
        let focus = self.focus;
        self.tiles[focus].held = None;
        let scroll = &mut self.tiles[focus].chat.scroll;
        if up {
            scroll.line_up(rows);
        } else {
            scroll.line_down(rows);
        }
    }

    fn mouse(&mut self, mouse: &MouseEvent) -> bool {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed = None;
                let at = Position::new(mouse.column, mouse.row);
                let Some(index) = self.tiles.iter().position(|tile| tile.column.contains(at)) else {
                    return false;
                };
                self.focus = index;
                self.publish_viewed();
                let tile = &mut self.tiles[index];
                tile.held = None;
                let selecting = tile.viewport.as_ref().is_some_and(|viewport| {
                    !panel::transcript_press(&mut tile.chat, viewport, mouse)
                        && panel::select_press(&mut tile.chat, viewport, mouse)
                });
                self.pressed = Some(Press {
                    view: tile.view,
                    selecting,
                });
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(press) = self.pressed else {
                    return false;
                };
                let Some(tile) = self.tiles.iter_mut().find(|tile| tile.view == press.view) else {
                    self.pressed = None;
                    return false;
                };
                if let Some(viewport) = tile.viewport.as_ref() {
                    if press.selecting {
                        panel::select_drag(&mut tile.chat, viewport, mouse);
                    } else if tile.chat.sidebar.bar_grab {
                        panel::bar_scroll(&mut tile.chat, viewport, mouse);
                    }
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(press) = self.pressed.take() else {
                    return false;
                };
                let Some(index) = self.tiles.iter().position(|tile| tile.view == press.view) else {
                    return false;
                };
                let chat = &mut self.tiles[index].chat;
                chat.sidebar.bar_grab = false;
                if press.selecting {
                    if !panel::select_release(chat) {
                        self.click(index, mouse);
                    } else if self.copy_on_select {
                        self.copy_selection(index);
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn tick(&mut self) {
        self.finish_copy();
        // Set before `LIVE` is read, so a change landing during this paint asks for another.
        PAINTED.store(true, Ordering::Release);
        // Every tile moves to its chain's head before anything below reads `tile.lane`.
        let mut moved = false;
        {
            let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
            for tile in &mut self.tiles {
                let before = tile.earlier.len();
                tile.follow_head(&map);
                moved |= tile.earlier.len() != before;
            }
        }
        if moved {
            self.publish_viewed();
        }
        // A lane with no tile keeps its failed sends queued until it is opened again.
        let mut failed = FAILED.lock().unwrap_or_else(PoisonError::into_inner);
        for tile in &mut self.tiles {
            let matched: Vec<&Failed> = failed
                .iter()
                .filter(|entry| entry.lane == tile.lane || tile.earlier.contains(&entry.lane))
                .collect();
            if let Some(last) = matched.last() {
                let mut lines: Vec<String> = matched
                    .iter()
                    .filter_map(|entry| entry.text.as_deref())
                    .flat_map(|text| text.split('\n').map(str::to_owned))
                    .collect();
                let inserted = lines.len();
                let input = &mut tile.chat.input;
                if inserted > 0 {
                    if input.lines().iter().all(String::is_empty) {
                        let row = inserted - 1;
                        let col = lines[row].len();
                        input.replace(lines, row, col);
                    } else {
                        let (row, byte_col) = input.byte_cursor();
                        lines.extend(input.lines().iter().cloned());
                        input.replace(lines, row + inserted, byte_col);
                    }
                }
                tile.notice = Some(last.message.clone());
            }
        }
        failed.retain(|entry| {
            !self
                .tiles
                .iter()
                .any(|tile| tile.lane == entry.lane || tile.earlier.contains(&entry.lane))
        });
        drop(failed);
        // Taken before the session files are read, so no lock is held across a read. A feed snapshot is
        // up to a second older than the poll's, so one lane never draws from both.
        let lives: Vec<Option<LaneLive>> = {
            let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
            let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
            self.tiles
                .iter()
                .map(|tile| match map.get(&tile.lane) {
                    // The feed carries this text only once the lane is viewed, so none is not known.
                    Some(row) if row.elsewhere() => row.streaming.clone().map(LaneLive::from_text),
                    _ => live.lanes.get(&tile.lane).cloned(),
                })
                .collect()
        };
        let states: Vec<(Option<Instant>, bool, bool, bool, bool)> = {
            let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
            self.tiles
                .iter()
                .map(|tile| {
                    map.get(&tile.lane).map_or(Default::default(), |row| {
                        // The feed may name another file for a revival than the chat has open.
                        let other_file = row.path.as_deref().is_some_and(|path| {
                            tile.chat.read_only_path().is_some_and(|open| open != path)
                        });
                        let settled = row.settled.is_some();
                        (row.turn_since, settled, row.elsewhere(), other_file, row.lane)
                    })
                })
                .collect()
        };
        let mut owed = false;
        let mut spinning = false;
        for ((tile, live), (since, settled, elsewhere, other_file, is_lane)) in
            self.tiles.iter_mut().zip(lives).zip(states)
        {
            tile.running_since = since;
            tile.replying = live.as_ref().is_some_and(|live| {
                live.blocks
                    .iter()
                    .any(|block| matches!(block, LiveBlock::Text { text } if !text.is_empty()))
            });
            spinning |= since.is_some();
            // The held row is one of the old file's.
            if other_file {
                tile.held = None;
            }
            if archived_file_restored(tile) {
                reopen_restored(tile);
            }
            if other_file || tile.chat.read_only_path().is_none() || tile.message.is_some() {
                tile.message = attach(tile, &self.archive, &self.texts);
            }
            if tile.chat.read_only_path().is_some() {
                owed |= tile.chat.follow_live(live.as_ref());
            }
            tile.take_pending(settled, elsewhere);
            // Until the live rows are known, the paint may clamp this; `painted` or the next tick
            // settles it. A settled lane and an agent row with no lane are sent none.
            if let Some(offset) = tile.held {
                tile.chat.scroll.set_offset(offset);
                if live.is_some() || settled || !is_lane {
                    tile.held = None;
                }
            }
        }
        owed |= self.settle_composer();
        if owed {
            want_frame();
        }
        if spinning && self.shown {
            want_frame_after(self.poll);
        }
    }

    fn frame_wait(&mut self) -> Option<Duration> {
        if take_frame() {
            return Some(self.frame);
        }
        // A gap between two chunks must not cost the loop's idle wait.
        let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        // A running copy and its done text need paints to be seen ending.
        (self.copying.is_some()
            || self.copied.is_some()
            || live.lanes.values().any(|lane| !lane.is_empty())
            || self.tiles.iter().any(|tile| tile.running_since.is_some()))
        .then_some(self.poll)
    }

    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect) {
        // Here and not in `tick`: the panel reads a changed theme between the two.
        self.take_look();
        if self.tiles.is_empty() {
            return;
        }
        // The classic design keeps its notice row and reply box under the tiles; the redesign's tiles each draw
        // the shared view's input box.
        let redesign = frank_sidebar::is_redesign();
        let notice = self.tiles[self.focus].notice.as_ref().filter(|_| !redesign);
        let [tiles_area, notice_area, reply_area, hint_area] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(u16::from(notice.is_some())),
            Constraint::Length(if redesign { 0 } else { REPLY_ROWS }),
            Constraint::Length(1),
        ])
        .areas(area);
        if !redesign {
            let tile = &self.tiles[self.focus];
            if let Some(notice) = notice {
                frame.render_widget(Paragraph::new(notice.as_str()), notice_area);
            }
            let typed = tile.chat.input.lines().join(" ");
            frame.render_widget(
                Paragraph::new(inbox_reply_box(&tile.lane, &typed, usize::from(reply_area.width))),
                reply_area,
            );
        }
        let count = self.tiles.len();
        let columns =
            Layout::horizontal(vec![Constraint::Ratio(1, count as u32); count]).split(tiles_area);
        let holds_keys = self.holds_keys();
        let map = TRANSCRIPTS.lock().unwrap_or_else(PoisonError::into_inner);
        for (index, (tile, column)) in self.tiles.iter_mut().zip(columns.iter()).enumerate() {
            let focused = index == self.focus;
            let [header, meta_area, body] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(*column);
            let head = map.get(&tile.lane).and_then(|row| row.head.as_ref());
            draw_header(frame, header, &tile.lane, head, count > 1 && focused);
            draw_meta(frame, meta_area, lane_meta(&tile.lane));
            if tile.chat.read_only_path().is_none()
                && let Some(message) = &tile.message
                && message != LOADING_TRANSCRIPT
                && tile.noticed.as_deref() != Some(message.as_str())
            {
                tile.chat.push_notice(message.clone());
                tile.noticed = Some(message.clone());
            }
            let entries = tile.chat.drawn_entries();
            let first_user = first_user(entries);
            let busy = tile.running_since.map(|since| {
                let elapsed = since.elapsed();
                let phase = if tile.replying {
                    BusyPhase::Replying
                } else {
                    BusyPhase::Thinking
                };
                Busy {
                    frame: phase_frame(elapsed, &self.look, phase),
                    elapsed_secs: elapsed.as_secs(),
                    phase,
                    stops_reply: true,
                    // Esc closes the view rather than interrupting.
                    hint: "",
                    live: None,
                }
            });
            let steering: Vec<String> = tile.pending.iter().map(|row| row.text.clone()).collect();
            let screen = ChatScreen {
                startup: None,
                entries,
                entry_revs: tile.chat.entry_revs(),
                turn_folds: tile.chat.turn_folds(),
                turn_lines: &[],
                input: tile.chat.input.lines(),
                input_keywords: tile.chat.keyword_ranges(),
                cursor: tile.chat.input.cursor(),
                input_scroll: tile.chat.input.view_scroll(),
                vim: self.vim_mode.then(|| tile.chat.input.vim_view()),
                busy,
                hint: tile.notice.as_deref().filter(|_| focused && redesign),
                expanded_thinking: tile.chat.expanded_thinking,
                expanded_bodies: tile.chat.expanded_bodies,
                footer: FooterData::default(),
                pending: PendingRows {
                    steering: &steering,
                    follow_up: &[],
                    hints: vec![],
                },
                popup: focused.then(|| tile.chat.popup_for_focus()).flatten(),
                popup_files: tile.chat.popup_is_files(),
                scroll: &tile.chat.scroll,
                earlier: false,
                tree: None,
                ask: None,
                approval: None,
                panel: None,
                btw_card: None,
                issue_card: None,
                issue_shape: IssueShape::Drawer,
                side_strip: None,
                composer_focused: focused && holds_keys && redesign,
                fx: FxAnchors::default(),
                selection: tile.chat.selection,
            };
            let place = ChatPlace {
                area: body,
                view: tile.view,
                framed: redesign,
                input: redesign,
                user_label: first_user,
            };
            let viewport = draw_chat(
                frame,
                &place,
                &screen,
                &self.look,
                &self.newline,
                &self.send_key,
                &self.interrupt,
            );
            painted(tile, *column, viewport);
        }
        // Escape closes the view only when no list or Vim draft in the focused composer takes it first.
        let back = if self.tiles.get(self.focus).is_some_and(|tile| self.escape_takes(tile)) {
            String::new()
        } else {
            format!("{} back · ", self.back_key)
        };
        let keys = format!("{back}{}", self.scroll_hint);
        let hint = if self.copied.is_some() {
            self.copy_done.clone()
        } else if holds_keys {
            format!("{} send · {keys}", self.send_key)
        } else {
            keys
        };
        frame.render_widget(
            Paragraph::new(hint.as_str()).style(Style::default().add_modifier(Modifier::DIM)),
            hint_area,
        );
    }
}

/// The lane view's header row: the back marker, the lane's name and seat, and on the right the state
/// dot and word, the dot the Agents row draws for that state. The focused tile of several reads reversed.
fn draw_header(frame: &mut Frame<'_>, area: Rect, lane: &str, head: Option<&Head>, focused: bool) {
    let (name, seat) = match head {
        Some(head) => (head.name.as_str(), head.seat.as_str()),
        None => (lane, ""),
    };
    let style = if focused {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    };
    let state = head.map_or_else(Line::default, |head| {
        let (dot, colour) = state_dot(head.state);
        Line::from(vec![
            Span::styled(format!("{dot} "), Style::default().fg(colour)),
            Span::raw(head.state),
        ])
    });
    let state_width = u16::try_from(state.width()).unwrap_or(0);
    let [name_area, state_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(state_width)]).areas(area);
    let seat = if seat.is_empty() {
        String::new()
    } else {
        format!("  ⟨{seat}⟩")
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw("◂ "),
            Span::styled(name, Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(seat),
        ]))
        .style(style),
        name_area,
    );
    frame.render_widget(Paragraph::new(state).style(style), state_area);
}

/// The meta row under the header: the model, elapsed run time and token total the Agents row shows for the lane,
/// in that order. A field the feed does not carry is left out; the seat is on the header.
fn draw_meta(frame: &mut Frame<'_>, area: Rect, meta: Option<LaneMeta>) {
    let Some(meta) = meta else {
        return;
    };
    let mut fields = Vec::new();
    if let Some(model) = meta.model.filter(|model| !model.is_empty()) {
        fields.push(model);
    }
    if !meta.time.is_empty() {
        fields.push(meta.time);
    }
    if meta.tokens.is_some() {
        fields.push(sum_text(meta.tokens));
    }
    frame.render_widget(
        Paragraph::new(fields.join("  ")).style(Style::default().add_modifier(Modifier::DIM)),
        area,
    );
}

