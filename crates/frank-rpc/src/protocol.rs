//! Two protocols share this module. Each has its own section below.
//!
//! The daemon wire (section 1) is what a client speaks to `frankd` over a socket: one
//! `Request` per line in, `ServerMsg` per line out. Its shape follows the D1 data shape in
//! the daemon plan kept in the store named by `orchestrate.store`, with the M5
//! reservations from the remote-review research note,
//! section 7 items 1-3.
//!
//! The stdio RPC protocol (section 2) is what `frank --mode rpc` reads on stdin and writes on
//! stdout. Its types follow pi's `rpc-types.ts`.
//!
//! Source: pi `packages/coding-agent/src/modes/rpc/rpc-types.ts@746d995`.

use crate::commands::entries::Op;
use crate::commands::reload::ReloadOutcome;
use crate::commands::stdio::session_lines::ChatState;
use frank_types::inbox::InboxItem;
use frank_panel_wire::{PanelPatch, PanelState, SessionRowView};
use frank_types::{
    AgentEvent, ApprovalMode, AssistantMessage, JudgeTally, LaneState, Message, Question,
    WorkflowVerdict,
};
use serde::{Deserialize, Serialize};
pub use crate::peer_tools::{DailySpend, PEER_TOOLS};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

// Section 1: the daemon wire.

/// The wire's major version. A peer whose major differs is refused at the hello, so it is bumped
/// only for a change an older peer cannot ignore. Version 2 added the session status triple to the
/// attach snapshot and the `status` message, and dropped the snapshot's `running` flag, which the
/// triple's `state` answers. Version 3 added the `profile` of an open and of a lane spawn. Version 4
/// replaced the spawn's `cwd`, `transcripts` and `resume` paths with a [`LaneTarget`] and added the
/// lane row's `host`, so a client that sends the old shape gets `VersionMismatch` instead of a lane
/// with no working directory. Version 5 added the `machine` lane target, the lane row's `branch`,
/// `head` and `remote`, `Op::Checkout`, `Op::LaneFetch` and the lane form of `Op::Journal`. Every
/// later additive change raises [`PROTOCOL_MINOR`] and names itself in [`Capabilities`] instead.
pub const PROTOCOL_VERSION: u32 = 5;

/// The wire's minor version within [`PROTOCOL_VERSION`]. Minor 1 added `minor` and `capabilities`
/// to the hello. Minor 2 added [`Op::Handover`](crate::commands::entries::Op::Handover), which is
/// what [`HANDOVER`] names. Minor 3 added the optional `goal` of `spawn_lane`, which [`LANE_BRIEF`]
/// names. Minor 4 added the `patches` flag of `subscribe` and the `feed_patch` message, which
/// [`PANEL_PATCH`] names. Minor 5 added [`Op::Agents`](crate::commands::entries::Op::Agents),
/// which [`HUB_AGENTS`] names. Minor 6 added the lane row's `inDaemon` and `daemonFootprint`, which
/// [`LANE_MEMORY`] names. Minor 7 added the `build` of `handover`, which the daemon compares
/// with the installed binary's build under `update.binDir` to refuse a handover from another
/// build (an earlier issue). Minor 8 added `Op::Refresh`, which [`REFRESH`] names, and the `build` of
/// `attach`. Minor 9 added `Op::LaneRevive`, which [`LANE_REVIVE`] names, so a batch
/// revive is one daemon op that continues each lane under its own id. Minor 10 windows every reply
/// that carries a transcript to the newest entries that fit a byte budget, and names the window it
/// sent, which [`TRANSCRIPT_WINDOW`] names. A peer that sends no minor is minor 0 and offers no
/// capability beyond the major's baseline. Minor 11 adds the `record_too_large` error code, which
/// the daemon sends only to a peer whose hello minor is 11 or more. Minor 12 adds `kind` to the
/// lane row and the job rows of the lanes reply, which [`JOB_ROWS`] names. Minor 13 adds the lane
/// row's `judge` tally, which [`LANE_JUDGE`] names. Minor 14 adds the tool call `id` of the `ask`
/// message, which [`ASK_ID`] names; a minor-13 daemon omits it, so it reads as empty. Minor 15 adds
/// [`Op::Pause`](crate::commands::entries::Op::Pause) and [`Op::Resume`](crate::commands::entries::Op::Resume),
/// which [`PAUSE`] names. Minor 16 adds `DaemonStatus.daily_spend` under the capability `daily_spend`.
/// Minor 17 adds `maxBytes` on Attach and Open and the `attach_window` capability, which
/// [`ATTACH_WINDOW`] names. Minor 18 adds [`Op::LaneFollow`](crate::commands::entries::Op::LaneFollow),
/// which [`LANE_FOLLOW`] names, so a client waits for a lane's settle in one call instead of polling.
/// Minor 19 adds [`Op::Awake`](crate::commands::entries::Op::Awake), which [`AWAKE`] names.
/// Minor 20 adds the stdio command `check_commands`, which [`CHECK_COMMANDS`] names.
/// Minor 21 adds the `steers` and `follow_ups` of the attach snapshot, which [`ATTACH_QUEUE`] names. It also
/// adds the `header` of the `attached` reply, the session header serialized as the first line of its
/// session file; it is serde-defaulted, so a minor-19 daemon omits it and it reads as absent.
/// Minor 22 adds the lane row's `settledAt`, the unix seconds a lane settled, which [`LANE_SETTLED`]
/// names.
/// Minor 23 adds [`Op::Reload`](crate::commands::entries::Op::Reload), which [`RELOAD`] names, with its
/// `ReloadReport` reply and the `reloading` push that comes before the daemon execs.
/// Minor 24 adds the lane row's `project`, which [`LANE_PROJECT`] names.
/// Minor 25 adds [`Op::Inbox`](crate::commands::entries::Op::Inbox), which [`INBOX`] names, answered by
/// `ServerMsg::Inbox` with the items the call touched.
/// Minor 26 adds the lane row's `listed` (bool), which [`LANE_LISTED`] names. False means `frank lane list`
/// and the panel omit the row, and `frank lane show` still answers. Absent on an older daemon, which reads as true.
/// Minor 27 adds the `urgent` of the `msg` op, which [`MSG_URGENT`] names: a steer at once for the root, sent only to a daemon that names it.
/// Minor 28 adds the `turns` of the `reloading` reply to [`Op::Reload`](crate::commands::entries::Op::Reload), which [`RELOAD`] names:
/// the running turns the drain waits for. It is serde-defaulted, so a minor-27 daemon omits it and it reads as zero.
/// Minor 29 adds the `id` of [`Op::Lanes`](crate::commands::entries::Op::Lanes): with it the reply is that one lane's
/// row, from the roster or else from the archive of lanes the roster retired (`listed` false), and empty when neither
/// holds it. It is serde-defaulted, so a minor-28 daemon ignores it and answers the whole roster.
/// Minor 30 adds the panel feed's `mail` section and `InboxView.settled`, and the inbox rows' sender, project,
/// body, reply count, state, answer and answer time. Each is serde-defaulted, so a minor-29 daemon omits them
/// and an inbox row reads as an open root decision with no body.
/// Minor 31 adds the `cpuPerCore` and `netRxHistory` of each machine's `HostInfo`. Both are serde-defaulted, so a
/// minor-30 daemon omits them and the Devices tab reads no per-CPU figures and no sparkline.
/// Minor 32 adds the op `put_login`, named by the capability `put_login`: a machine ships a refreshed provider
/// login to a peer, which writes it to its own store. A client sends it only to a daemon that names the capability.
/// Minor 33 adds `after` to [`Op::Journal`](crate::commands::entries::Op::Journal) and `at` to its reply, which
/// [`JOURNAL_AFTER`] names: a lane's session is copied by the bytes its machine appended since the last copy.
/// Minor 34 adds `ownStalled` to each lane row: `stalled` without the blocked-wait mark a parent's open `task` wait
/// sets on its row. A `task` wait returns a waited child on this flag alone, so a child blocked on its own stalled
/// children is never handed back to its parent. It is serde-defaulted, so a minor-33 daemon omits it and reads as
/// false. No op and no capability changes.
/// Minor 35 adds the `id` of the event `toolcall_start`: the call's id when the provider has it at the start of the
/// call's arguments. It is serde-defaulted, so a minor-34 daemon sends none, and the chat draws the call's card when
/// its execution starts.
/// Minor 37 adds the op `ship_logins`, named by the capability `ship_logins`: a machine asks a peer to ship its own
/// shared provider logins back over `put_login`. A client sends it only to a daemon that names the capability.
/// Minor 38 adds [`Op::LookReload`](crate::commands::entries::Op::LookReload) and the `look_reload` message it
/// pushes, which [`LOOK_RELOAD`] names: a studio write wakes every attached interactive chat to re-read its
/// look files at once instead of at its next poll tick.
/// Minor 39 adds [`Op::Schedule`](crate::commands::entries::Op::Schedule) and its reply
/// [`ServerMsg::Schedules`], which [`SCHEDULE`] names: recurring lane schedules managed by the daemon.
/// Minor 40 names the capability `turn_settings`, which [`TURN_SETTINGS`] names: a daemon that names it applies `set_model`, `set_thinking_level`, `set_fast_mode`, `set_advisor`, `set_session_title` and `export_html` while a turn
/// runs. A daemon below minor 40 does not name it, and a client keeps those commands for the reply's end.
/// Minor 41 adds [`Op::SessionsPrune`](crate::commands::entries::Op::SessionsPrune) and its reply
/// [`ServerMsg::SessionsPruned`], which [`SESSIONS_PRUNE`] names: the retention prune of unloaded sessions.
/// Minor 42 adds the `Remind` call of the op `inbox`, which [`INBOX_REMIND`] names: a reminder the daemon holds and posts when its time comes. A client sends it only to a daemon that names the capability.
/// Minor 43 adds `DaemonStatus.seats` under the capability `seat_list`, which [`SEAT_LIST`] names: the seat names the daemon's agent dir loads, so a placing daemon sees which seats a peer can run.
/// Minor 44 names the capability `busy_commands`, which [`BUSY_COMMANDS`] names: a daemon that names it serves `clone`, `share`, `subagents`, `set_vibe`, `set_plan` and `set_profile` while a turn runs. A daemon below minor 44 does not name it, and a client keeps those commands for the reply's end.
/// Minor 45 adds [`Op::LaneLand`](crate::commands::entries::Op::LaneLand) and its reply [`ServerMsg::LaneLanded`], which [`CAP_LANE_LAND`] names, and the hello's `client_root`, the identity
/// of a foreign harness, which [`CAP_ADAPTER_SCOPE`] names. A client sends `lane_land` only to a daemon
/// that names [`CAP_LANE_LAND`]; a daemon below minor 45 reads a hello with no `client_root` as it always did.
/// Minor 46 adds `installed` to [`Op::Reload`](crate::commands::entries::Op::Reload), which `frank daemon restart` sets so the exec takes `update.binDir`'s build. It is serde-defaulted, so a minor-45 daemon ignores it and execs
/// `daemon.binary` as before.
/// Minor 47 names the capability `lane_revive_worktree`, which [`LANE_REVIVE_WORKTREE`] names: a daemon that names it takes `require_worktree` on a revive and refuses one whose worktree is gone. A client sends the flag only to such a daemon.
/// Minor 48 adds `interactive` to [`OpenRequest`](crate::commands::open::OpenRequest): the chat screen marks its open, so a held session recorded under `printProfile` moves to `activeProfile`. It is serde-defaulted, so a minor-47
/// daemon ignores it and keeps the recorded profile.
/// Minor 49 adds `interactive` to [`Attach`](crate::commands::attach::Attach): the chat screen's attach moves a held `printProfile` session to `activeProfile`, as its open does. Serde-defaulted; a minor-48 daemon ignores it.
/// Minor 50 adds [`Op::LaneModel`](crate::commands::entries::Op::LaneModel), which [`LANE_MODEL`] names: the switch of a running lane's model. A client sends it only to a daemon that names the capability; an older
/// daemon cannot decode the op.
/// Minor 51 adds `wait_ms` to [`ReloadOutcome::Reloading`](crate::commands::reload::ReloadOutcome::Reloading): the daemon's own budget for the wait before it execs, which the client waits on. Serde-defaulted; a minor-50
/// daemon omits it, so it reads as 0 and the client uses its own estimate.
/// Minor 52 adds `name` to the `toolcallStart` event of a streamed `message_update`: the tool's name, which lets the chat draw the call's card while its arguments stream. Serde-defaulted; a minor-51 daemon omits
/// it, so it reads as empty and the chat draws the card once the arguments name a tool.
/// Minor 53 adds `ServerMsg::Resync`, which a daemon sends an attached chat in place of closing its connection when that chat's queue was full and dropped events; a minor-52 peer gets its connection closed on that
/// overflow and rejoins instead, so it never receives a variant it cannot decode.
/// Minor 53 adds `btw_last` to the attach snapshot, the session's last terminal `/btw` outcome, so a chat whose queue
/// dropped that broadcast still finishes its card on a resync. It is serde-defaulted, so a minor-52 daemon omits it.
/// Minor 54 adds `DaemonStatus.missing_tools`; its note lives in `crate::peer_tools`.
/// Minor 55 adds `DaemonStatus.approval_mode` and `DaemonStatus.anthropic_accounts` (labels only), and `approvalMode` on the lane spawn wire, which a placing daemon sends so the peer lane runs
/// under the placing machine's mode. Serde-defaulted; a minor-54 peer omits them (mode `None`,
/// accounts empty), so a placer can tell an older peer dropped the mode.
/// Minor 56 adds `LaneRow.start_head` (serde-defaulted `Option<String>`); a minor-55 peer omits it and reads it as `None`.
/// Minor 57 adds [`Op::LaneForget`](crate::commands::entries::Op::LaneForget), which [`LANE_FORGET`] names: the move of one settled lane from the roster into the archive. A client sends it only to a daemon that names
/// the capability; an older daemon cannot decode the op.
/// Minor 58 adds the `Reopen` call of the op `inbox`, which [`INBOX_REOPEN`] names: an answered item is open again. A client sends it only to a daemon that names the capability.
/// Minor 59 adds `DaemonStatus.account_usage` (serde-defaulted `Vec<AccountUsage>`); a minor-58 peer omits it and reads it as empty.
/// Minor 59 also adds the lane row's `tier`, recorded from its seat at admission; a minor-58 daemon omits it and it reads as `worker`.
/// Minor 60 adds `print` to [`Attach`](crate::commands::attach::Attach), serde-defaulted, so a minor-58 daemon ignores it.
/// Minor 61 adds the lane row's `session_cwd`, serde-defaulted; a minor-60 daemon omits it and it reads as absent.
/// Minor 62 adds `DaemonStatus.forecast` (serde-defaulted, skipped when empty `Vec<ForecastRow>`); a minor-61 peer omits it and reads it as empty.
/// Minor 63 adds the [`Op::MailInbox`](crate::commands::entries::Op::MailInbox) reply of mail envelopes and its `after` field, which [`MAIL_INBOX`] names,
/// and the `report_to` of `spawn_lane`, which [`REPORT_TO`] names. A client sends each only to a daemon that names it; `after` is serde-defaulted, so a minor-62 daemon ignores it.
/// Minor 64 adds the lane row's `throttled` (serde-defaulted, absent when false): true while the daemon's CPU sampler holds the lane's process groups stopped (SIGSTOP) for `lanes.laneCpuCapPercent`, resumed one sample later. A minor-63 daemon omits it and it reads false.
/// Minor 65 adds `DaemonStatus.refill` (serde-defaulted, skipped when `None`): whether the daemon's lane pool is on, `lanes.refill` as its last refill pass read it. A minor-64 daemon omits it and it reads `None`.
/// Minor 66 adds the `cpuPressure` of each machine's `HostInfo`, serde-defaulted, so a minor-65 daemon omits it.
/// Minor 67 adds [`Op::LaneMove`](crate::commands::entries::Op::LaneMove), which [`LANE_MOVE`] names: the move of one running lane to another machine. A client sends it only to a daemon that names the capability; an older
/// daemon cannot decode the op.
/// Minor 68 adds the lane row's `live` (serde-defaulted, skipped when `None`): the thinking, reply text, tool arguments and running calls of the one-lane `lanes` reply. A minor-67 daemon omits it and it reads `None`.
/// Minor 69 adds `inbox_rows` to [`Subscribe`](crate::commands::subscribe::Subscribe) and to the `feed_patch` message: an inbox change as rows, sent only to a subscriber that sets the flag. Serde-defaulted; a minor-68
/// daemon ignores the flag and sends the whole section. No capability: a client applies whichever form arrives.
/// Minor 70 adds the stdio command `freeze`, which [`FREEZE`] names: the session's edit limit. A client sends it only to a daemon that names the capability.
/// Minor 71 adds `viewed` to [`Subscribe`](crate::commands::subscribe::Subscribe): the lanes whose `streaming` text the feed carries. Serde-defaulted; a client that omits it is sent every lane's text, and a minor-70
/// daemon ignores it and sends every lane's text. No capability: a client reads either form.
/// Minor 71 also adds `runningOrUnder` to [`Op::Lanes`](crate::commands::entries::Op::Lanes), which a daemon sends to
/// a peer's roster: the reply holds the running top-level rows and the rows under the named lanes. It is
/// serde-defaulted, so a minor-70 daemon ignores it and answers every row. No capability.
/// Minor 72 adds the stdio command `session_lines` and the open target [`Target::Carry`], which [`SESSION_CARRY`] names: a
/// chat's saved session goes to another daemon as its raw lines and goes on there under its own id, on the same turn and in
/// the same plan, vibe and fast mode. A client sends either only
/// to a daemon that names the capability; an older daemon cannot decode them.
/// Minor 72 also adds the lane row's `step`, serde-defaulted and skipped when `None`; an older daemon omits it and it reads as absent.
/// Minor 73 adds [`Op::LaneServices`](crate::commands::entries::Op::LaneServices) and its reply
/// [`ServerMsg::LaneServices`], which [`LANE_SERVICES`] names: the list and stop of running `persist` services. A client
/// sends it only to a daemon that names the capability.
/// Minor 73 also adds [`Op::LaneBudget`](crate::commands::entries::Op::LaneBudget), which [`LANE_BUDGET`] names: a lane's caps are read, or set on a running lane and for a stopped lane's next revive. A client sends
/// it only to a daemon that names the capability; an older daemon cannot decode the op.
/// Minor 74 adds `reclaim_refused` to [`ServerMsg::SessionsPruned`]: why the prune did not shrink the session
/// database. It is serde-defaulted and skipped when `None`, so a minor-73 daemon omits it and it reads as absent,
/// and a minor-73 client ignores it. No capability.
/// Minor 75 adds [`Op::Playbooks`](crate::commands::entries::Op::Playbooks) and its reply
/// [`ServerMsg::Playbooks`], which [`PLAYBOOKS`] names: the playbooks a run in a folder loads, for the web page. A client
/// sends it only to a daemon that names the capability; an older daemon cannot decode the op.
/// Minor 76 adds `observer` to the hello: the client only follows the session and never answers an ask, so the
/// daemon sends it no ask and does not count it as attached. Serde-defaulted; a minor-75 daemon ignores it and
/// treats the connection as interactive.
/// Minor 77 adds optional `detail` and `picture` to each [`Question`] in `ServerMsg::Ask` and [`AskRow`],
/// which [`ASK_DETAIL_MINOR`] names. The daemon sends a peer whose hello names a lower minor the same questions
/// without both fields, since that peer's `Question` refuses them as unknown fields. Both are serde-defaulted,
/// so a newer client reads a question without them as before.
/// Minor 78 adds optional `read` to each [`Question`] in `ServerMsg::Ask` and [`AskRow`], which [`ASK_READ_MINOR`]
/// names. The daemon sends a peer whose hello names a lower minor the same questions without `read`, since that
/// peer's `Question` refuses it as an unknown field.
/// Minor 79 adds [`Op::ShipRelays`], which [`SHIP_RELAYS`] names: a chat asks its local daemon to
/// send relay rows to a machine before attaching to it.
/// Minor 80 adds `round` to [`TranscriptWindow`], serde-defaulted; a minor-79 daemon omits it and it reads false. No capability.
/// Minor 81 adds `pool.tally` to the panel document, the running lanes by tier with today's settled ones, and takes a
/// lane row's `tier` from its seat and its parent. `tally` is serde-defaulted, so a minor-80 daemon omits it and it
/// reads as absent. No capability.
/// Minor 82 adds `reply_chars` to [`Subscribe`](crate::commands::subscribe::Subscribe) and `reply_rows` to the feed's lane
/// rows, which [`REPLY_CHARS_MINOR`] names: the end of a streaming reply whose text the client did not ask for, at the
/// length it asks for. Serde-defaulted; a client that omits it is sent no `reply_rows`. A minor-81 daemon ignores it and
/// sends none, so a client asks that daemon for every lane's text. No capability.
/// Minor 83 adds [`Op::PutKbMap`](crate::commands::entries::Op::PutKbMap), which [`PUT_KB_MAP`] names: a placing
/// machine sends the text of its knowledge base map to the machine it places a lane on, which writes it to its own
/// agent folder. A client sends it only to a daemon that names the capability; an older daemon cannot decode the op.
/// Minor 84 adds [`Op::Approvals`](crate::commands::entries::Op::Approvals), which [`APPROVALS`] names: a chat lists the
/// approval tickets its session waits on, or answers one, in the daemon's own journal. A client sends it only to a daemon
/// that names the capability; an older daemon cannot decode the op.
/// Minor 85 adds `delivered` to a lane row: whether the lane's result reached its launcher, by the children ledger of the
/// daemon that ran the lane, so a helper on a peer shows it too. Set on a settled lane only; serde-defaulted, so a minor-84
/// daemon omits it and it reads false. No capability.
/// Minor 86 adds `warnings` to the `attached` reply: the chat's build warnings, such as a broken rule file, so an attached
/// client shows them instead of the daemon's stderr keeping them. Serde-defaulted, so a minor-85 daemon omits it and it reads empty.
/// No capability.
/// Minor 87 adds the stdio command `undo`, which [`UNDO`] names: the last turn's file changes, put back. A client sends it only to a daemon that names the capability.
/// Minor 88 adds the `Warning` message: a session-wide warning a turn raised, such as the subscription-login notice. A
/// client that does not know it ignores it; an older client cannot decode it, so it is sent only on a turn that raised one.
/// No capability.
pub const PROTOCOL_MINOR: u32 = 88;

/// The protocol minor that added `detail` and `picture` to [`Question`]. A daemon strips both from every
/// question it sends a peer whose hello names a lower minor, whose `Question` refuses unknown fields.
pub const ASK_DETAIL_MINOR: u32 = 77;

/// The protocol minor that added `read` to [`Question`]. A daemon strips it from every question it sends a peer
/// whose hello names a lower minor, whose `Question` refuses unknown fields.
pub const ASK_READ_MINOR: u32 = 78;

/// The protocol minor that added `reply_chars` to [`Subscribe`](crate::commands::subscribe::Subscribe).
pub const REPLY_CHARS_MINOR: u32 = 82;

/// The questions as a peer whose hello names `minor` reads them: without `read` below [`ASK_READ_MINOR`], and
/// without `detail` and `picture` too below [`ASK_DETAIL_MINOR`], since that peer's `Question` refuses unknown fields.
pub fn questions_for_minor(minor: u32, questions: &[Question]) -> Vec<Question> {
    if minor >= ASK_READ_MINOR {
        questions.to_vec()
    } else if minor >= ASK_DETAIL_MINOR {
        questions.iter().cloned().map(Question::without_read).collect()
    } else {
        questions.iter().cloned().map(Question::without_extras).collect()
    }
}

/// The capability a daemon names when its transcript replies are windowed: `attached`, the mirror, `get_messages`, `get_tree`, `branch_messages` and `get_fork_messages` carry the newest entries
/// that fit a budget, with a `window` that says where they start.
pub const TRANSCRIPT_WINDOW: &str = "transcript_window";

/// The capability a daemon names when it windows an attach snapshot to the `maxBytes` the client
/// asks on `Attach` or `Open`. A client sends `maxBytes` only to a daemon that names it.
pub const ATTACH_WINDOW: &str = "attach_window";

/// The `maxBytes` to send on an attach or open: `asked` when the daemon names [`ATTACH_WINDOW`], else
/// None, so an older daemon gets no field it cannot read.
pub fn window_budget(capabilities: &Capabilities, asked: usize) -> Option<usize> {
    capabilities.has(ATTACH_WINDOW).then_some(asked)
}

/// The capability a daemon names when it takes [`Op::Refresh`] and reports the build of each
/// attached chat. A client sends `refresh` only to a daemon that names it.
pub const REFRESH: &str = "refresh";

/// The capability a daemon names when it takes [`Op::LookReload`](crate::commands::entries::Op::LookReload)
/// and pushes `ServerMsg::LookChanged` to the attached interactive chats. A client sends `look_reload`
/// only to a daemon that names it.
pub const LOOK_RELOAD: &str = "look_reload";

/// The capability a daemon names when it takes [`Op::Schedule`](crate::commands::entries::Op::Schedule)
/// and answers with [`ServerMsg::Schedules`]. A client sends `schedule` only to a daemon that names it.
pub const SCHEDULE: &str = "schedule";

/// The capability a daemon names when it takes [`Op::SessionsPrune`](crate::commands::entries::Op::SessionsPrune)
/// and answers with [`ServerMsg::SessionsPruned`]. A client sends `sessions_prune` only to a daemon that names it.
pub const SESSIONS_PRUNE: &str = "sessions_prune";

/// The capability a daemon names when it takes [`Op::Reload`] and pushes `ServerMsg::Reloading` before it
/// execs. A client sends `reload` only to a daemon that names it.
pub const RELOAD: &str = "reload";

/// The capability a daemon names when it takes [`Op::PutLogin`] and writes the login to its own store.
/// A client sends `put_login` only to a daemon that names it.
pub const PUT_LOGIN: &str = "put_login";

/// The capability a daemon names when it takes [`Op::PutRelayRows`] and writes the rows to its own
/// `relay.toml`. A client sends `put_relay_rows` only to a daemon that names it.
pub const PUT_RELAY_ROWS: &str = "put_relay_rows";

/// The capability a daemon names when it takes [`Op::PutKbMap`] and writes the map to its own agent
/// folder. A client sends `put_kb_map` only to a daemon that names it.
pub const PUT_KB_MAP: &str = "put_kb_map";

/// The capability a daemon names when it takes [`Op::ShipRelays`] and sends its relay rows to a peer.
pub const SHIP_RELAYS: &str = "ship_relays";

/// The capability a daemon names when it takes [`Op::MailInbox`](crate::commands::entries::Op::MailInbox) and its `after` field.
/// A client sends `mail_inbox` only to a daemon that names it.
pub const MAIL_INBOX: &str = "mail_inbox";

/// The capability a daemon names when it takes `report_to` on `spawn_lane`. A client sends `report_to` only to a daemon that names it.
pub const REPORT_TO: &str = "report_to";

/// The capability a daemon names when it takes [`Op::ShipLogins`] and ships its own shared logins to its peers.
/// A client sends `ship_logins` only to a daemon that names it.
pub const SHIP_LOGINS: &str = "ship_logins";

/// The capability a daemon names when its `Op::Journal` takes `after` and its reply carries `at`. A client
/// sends `after` only to a daemon that names it: an older daemon answers the whole session, with no `at`.
pub const JOURNAL_AFTER: &str = "journal_after";

/// The capability a daemon names when it takes `handover`: a restart asks for it so the lanes it
/// has are left `Running` for the next daemon instead of drained and cancelled. A daemon that does
/// not name it is drained by SIGTERM as every build is.
pub const HANDOVER: &str = "handover";
/// The capability a daemon names when it renders a `spawn_lane` `goal` into the lane's launch brief. A daemon without it runs `task` as the lane's text, so a client sends a `goal` only to a
/// daemon that names it.
pub const LANE_BRIEF: &str = "lane_brief";

/// The capability a daemon names when it takes [`Op::LaneRevive`](crate::commands::entries::Op::LaneRevive). A client sends that op only to a daemon that names it: an older daemon cannot decode it, and a
/// client that fell back to `spawn_lane` would start new lanes instead of continuing these.
pub const LANE_REVIVE: &str = "lane_revive";

/// The capability a daemon names when it takes [`Op::LaneModel`](crate::commands::entries::Op::LaneModel).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const LANE_MODEL: &str = "lane_model";

/// The capability a daemon names when it takes [`Op::LaneForget`](crate::commands::entries::Op::LaneForget).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const LANE_FORGET: &str = "lane_forget";

/// The capability a daemon names when it takes [`Op::Playbooks`](crate::commands::entries::Op::Playbooks).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const PLAYBOOKS: &str = "playbooks";

/// The capability a daemon names when it takes [`Op::Approvals`](crate::commands::entries::Op::Approvals).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const APPROVALS: &str = "approvals";

/// The capability a daemon names when it takes [`Op::LaneServices`](crate::commands::entries::Op::LaneServices).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const LANE_SERVICES: &str = "lane_services";

/// The capability a daemon names when it takes [`Op::LaneMove`](crate::commands::entries::Op::LaneMove).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const LANE_MOVE: &str = "lane_move";

/// The capability a daemon names when it takes [`Op::LaneBudget`](crate::commands::entries::Op::LaneBudget).
/// A client sends that op only to a daemon that names it: an older daemon cannot decode it.
pub const LANE_BUDGET: &str = "lane_budget";

/// The capability a daemon names when it takes `require_worktree` on a revive and refuses a revive
/// whose worktree is gone. A client sends the flag only to a daemon that names it.
pub const LANE_REVIVE_WORKTREE: &str = "lane_revive_worktree";

/// The capability a daemon names when it takes [`Op::LaneFollow`](crate::commands::entries::Op::LaneFollow): the lane's settled row, answered once the lane settles. A client sends that op only to a daemon
/// that names it; an older daemon is polled with `lanes` at `lanes.followPollMs`.
pub const LANE_FOLLOW: &str = "lane_follow";

/// The capability a daemon names when it sends a panel-feed subscriber that asked for `patches` the changes since its last document instead of every document whole. A daemon that does not name
/// it sends the whole document on each change, so a client asks for patches only of a daemon that
/// names it.
pub const PANEL_PATCH: &str = "panel_patch";

/// The capability a daemon names when it lists hub agents. A client sends [`Op::Agents`] only to
/// a daemon that names it. An older daemon cannot decode the op.
pub const HUB_AGENTS: &str = "hub_agents";

/// The capability a daemon names when its lane rows carry `inDaemon` and `daemonFootprint`.
pub const LANE_MEMORY: &str = "lane_memory";

/// The lanes reply carries a row of kind `job` per running background job of a held chat session,
/// and each lane row names its `kind`.
pub const JOB_ROWS: &str = "job_rows";

/// The capability a daemon names when its lane rows carry `judge`, the settle judge's tally.
pub const LANE_JUDGE: &str = "lane_judge";

/// The capability a daemon names when its `ask` messages carry the tool call `id`.
pub const ASK_ID: &str = "ask_id";

/// The capability a daemon names when it takes [`Op::Pause`](crate::commands::entries::Op::Pause)
/// and [`Op::Resume`](crate::commands::entries::Op::Resume).
pub const PAUSE: &str = "pause";

/// The capability a daemon names when it takes [`Op::Awake`](crate::commands::entries::Op::Awake).
pub const AWAKE: &str = "awake";

/// The capability a daemon names when it takes [`Op::Inbox`](crate::commands::entries::Op::Inbox).
/// A client sends that op only to a daemon that names it.
pub const INBOX: &str = "inbox";

/// The capability a daemon names when it takes the `Remind` call of [`Op::Inbox`](crate::commands::entries::Op::Inbox).
/// A client sends that call only to a daemon that names it.
pub const INBOX_REMIND: &str = "inbox_remind";

/// The capability a daemon names when it takes the `Reopen` call of [`Op::Inbox`](crate::commands::entries::Op::Inbox).
/// A client sends that call only to a daemon that names it.
pub const INBOX_REOPEN: &str = "inbox_reopen";

/// The capability a daemon names when its attach snapshot carries `steers` and `follow_ups`, the
/// session's queued texts. A daemon that does not name it sends neither, so an attaching chat draws
/// no pending rows for a queue it was never told about.
pub const ATTACH_QUEUE: &str = "attachQueue";

/// The capability a daemon names when it answers the stdio command `check_commands`, which a held
/// print or json run asks for every message before its first turn. A daemon without it is not
/// asked, and keeps the per-prompt refusal.
pub const CHECK_COMMANDS: &str = "check_commands";

/// The capability a daemon names when its lane rows carry `settledAt`. A client prints the day's
/// workflow rate only from a daemon that names it: an older daemon's rows read as unsettled in time.
pub const LANE_SETTLED: &str = "lane_settled";

/// The capability a daemon names when its lane rows carry `project`, the main checkout a lane's cwd
/// belongs to. A client filters by project only on a daemon that names it.
pub const LANE_PROJECT: &str = "lane_project";

/// The capability a daemon names when its lane rows carry `listed`. A client omits a row whose `listed` is
/// false only from a daemon that names it.
pub const LANE_LISTED: &str = "lane_listed";

/// The capability a daemon names when it takes `urgent` on the `msg` op. A client sends `urgent` only to a daemon that names it.
pub const MSG_URGENT: &str = "msg_urgent";

/// The capability a daemon names when it applies `set_model`, `set_thinking_level`, `set_fast_mode`,
/// `set_advisor`, `set_session_title` and `export_html` while a turn runs, so the reply's next request uses the
/// change. A daemon without it refuses them with `session is busy`, and a client keeps such a command for the
/// reply's end instead.
pub const TURN_SETTINGS: &str = "turn_settings";

/// The capability a daemon names when it serves `clone`, `share`, `subagents`, `set_vibe`, `set_plan` and
/// `set_profile` while a turn runs. A daemon without it refuses them with `session is busy`, and a client keeps
/// such a command for the reply's end instead.
pub const BUSY_COMMANDS: &str = "busy_commands";

/// The capability a daemon names when it takes the stdio command `freeze`. A client sends it only to a daemon that names it.
pub const FREEZE: &str = "freeze";

/// The capability a daemon names when its `rewind` leaves the turns in the session file and takes the last rewind back for
/// `turns: 0`. A client sends `turns: 0` only to a daemon that names it.
pub const REWIND_UNDO: &str = "rewind_undo";

/// The capability a daemon names when it takes the stdio command `undo`. A client sends it only to a daemon that names it.
pub const UNDO: &str = "undo";

/// The capability a daemon names when it gives a session out with the stdio command `session_lines` and
/// takes one in with [`Target::Carry`]. `/attach` needs it on the machine it leaves and on the one it goes to.
pub const SESSION_CARRY: &str = "session_carry";

/// The capability a daemon names when its status carries `daily_spend`. A client reads that field
/// only from a daemon that names it.
pub const DAILY_SPEND: &str = "daily_spend";

/// The capability a daemon names when its status carries `seats`. A placing daemon reads that field
/// after the build check, which a same-build peer always passes.
pub const SEAT_LIST: &str = "seat_list";

/// The capability a daemon names when it applies the policy of a hello's `client_root`: the foreign
/// harness's allowed roots, lane cap and spend cap. A daemon without it treats the `client_root` as
/// absent, so a client that holds a root refuses to talk to such a daemon (see
/// [`adapter_scope_refusal`]). The root's `id` is self-asserted: a daemon must hang the policy on the
/// connection (its socket or token), not on the id, which proves nothing about who sent it.
pub const CAP_ADAPTER_SCOPE: &str = "adapter_scope";

/// The capability a daemon names when it takes [`Op::LaneLand`](crate::commands::entries::Op::LaneLand).
/// A client sends that op only to a daemon that names it.
pub const CAP_LANE_LAND: &str = "lane_land";

/// The identity of a foreign harness that talks to the daemon as its root, sent on the hello. Its `id`
/// is the name the harness gives itself: it is self-asserted and proves nothing about the sender. Any
/// policy keyed on it must hang on the connection (socket or token), and the daemon validates and bounds
/// the id where it reads the hello (required by the daemon's admission unit, not yet in this build).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRoot {
    pub id: String,
}

/// The optional features a daemon offers beyond its major's baseline, by name. Names are strings
/// so a name a newer daemon sends still decodes on an older client, which treats it as absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Capabilities(BTreeSet<String>);

impl Capabilities {
    pub fn from_names<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(names.into_iter().map(Into::into).collect())
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

/// What this build's daemon offers beyond the major's baseline. Every wire feature added after
/// minor 0 adds its name here, and a client gates its use on [`Capabilities::has`].
pub fn served() -> Capabilities {
    Capabilities::from_names([
        HANDOVER,
        LANE_BRIEF,
        PANEL_PATCH,
        HUB_AGENTS,
        LANE_MEMORY,
        JOB_ROWS,
        LANE_JUDGE,
        ASK_ID,
        REFRESH,
        LOOK_RELOAD,
        RELOAD,
        PUT_LOGIN,
        PUT_RELAY_ROWS,
        PUT_KB_MAP,
        SHIP_RELAYS,
        SHIP_LOGINS,
        JOURNAL_AFTER,
        LANE_REVIVE,
        LANE_MODEL,
        LANE_FORGET,
        LANE_SERVICES,
        LANE_MOVE,
        LANE_BUDGET,
        LANE_REVIVE_WORKTREE,
        TRANSCRIPT_WINDOW,
        ATTACH_WINDOW,
        PAUSE,
        DAILY_SPEND,
        SEAT_LIST,
        PEER_TOOLS,
        LANE_FOLLOW,
        AWAKE,
        ATTACH_QUEUE,
        CHECK_COMMANDS,
        LANE_SETTLED,
        INBOX,
        INBOX_REMIND,
        INBOX_REOPEN,
        LANE_PROJECT,
        LANE_LISTED,
        MSG_URGENT,
        TURN_SETTINGS,
        BUSY_COMMANDS,
        SCHEDULE,
        SESSIONS_PRUNE,
        MAIL_INBOX,
        REPORT_TO,
        FREEZE,
        REWIND_UNDO,
        SESSION_CARRY,
        PLAYBOOKS,
        APPROVALS,
        UNDO,
    ])
}

mod capability_refusals;

pub use capability_refusals::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

/// One ask waiting for an answer, as `Op::Asks` lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskRow {
    pub session: String,
    pub ask: u64,
    pub questions: Vec<Question>,
    pub other_label: String,
}

/// One hub envelope, the wire form of a message in an agent's inbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessage {
    pub seq: u64,
    pub from: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    /// Unix ms when the envelope was appended. Absent for an envelope written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fanout: bool,
}

/// One recipient's outcome for an `Op::Msg`, the wire form of a hub receipt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsgReceipt {
    pub to: String,
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Target {
    New,
    Continue,
    Id { id: String },
    Path { path: PathBuf },
    /// The session another daemon gave out with `session_lines`: its raw JSONL lines, the header first.
    /// The daemon saves them as its own session of that id and opens it. When it already has that
    /// session it adds the lines it lacks, and refuses the open when its copy holds messages these
    /// lines do not. The open's `model` is the one the chat ran on; a daemon that cannot run it opens
    /// the session on its own usual model, and the snapshot names the model in force. The session opens
    /// on the turn and in the modes `state` names, and a daemon that cannot do that refuses the open.
    Carry {
        lines: Vec<String>,
        #[serde(default)]
        state: ChatState,
    },
}

/// Where a spawned lane runs, as the daemon that receives the spawn resolves it. A variant carries
/// no path that only the sender can read: `Local` is for a sender on the daemon's own machine,
/// `Repo` for one that is not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaneTarget {
    /// A directory on the daemon's machine. `transcripts` is the directory the lane's session file
    /// is written in, and `resume` the session file it resumes. Absent `transcripts` saves in the
    /// project's session directory.
    Local {
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcripts: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<PathBuf>,
    },
    /// A commit of a repository, named by its remote URL. The daemon maps `repo` to its own
    /// checkout through its `[repos]` settings and starts the lane's worktree at the full commit
    /// SHA `base`, fetching it first when the checkout lacks it. It never starts from `HEAD`.
    /// `resume` is a session id the daemon finds in its own session directory for that checkout.
    /// The spawn's `key` is its idempotency key, for every target: a repeat of a spawn with a key
    /// the daemon has seen returns that lane's row, whatever state the lane is in, and starts
    /// nothing. A spawn that resumes a session has no such key, since it revives a lane that ran
    /// under the same `key`.
    Repo {
        repo: String,
        base: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<String>,
    },
    /// A lane on the peer machine `machine`, started from the commit that `HEAD` names in the
    /// checkout at `cwd` on the daemon's own machine. The daemon makes that commit available to the
    /// machine, sends it a `Repo` spawn, and mirrors the lane as one of its own rows. `transcripts`
    /// is the directory the lane's transcript is copied to here. The machine's daemon never
    /// receives this variant, so no path of the sender reaches it.
    Machine {
        machine: String,
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcripts: Option<PathBuf>,
    },
}

/// One attached chat and the build it reported at attach, as `ServerMsg::RefreshReport` lists it.
/// `build` is `None` when the chat's client sent no build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBuild {
    pub session: String,
    pub build: Option<String>,
}

/// One hub agent, as `Op::Agents` lists it. `state` is `running`, `idle` or `parked`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPresence {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub seat: String,
    pub state: String,
    pub doing: String,
    pub unread: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneBudget {
    pub max_requests: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_usd_micros: Option<u64>,
    pub max_wall_secs: Option<u64>,
    pub max_account_usage: Option<u32>,
}

/// CPU and memory of a lane's process groups. Seconds and peaks are the largest the daemon's
/// samples saw, so a process that came and went between two samples is missed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneProcs {
    /// CPU seconds of the lane's own processes, compiles left out.
    pub cpu_secs: f64,
    /// Largest resident MiB of the same processes.
    pub peak_rss: u64,
    /// CPU seconds of cargo, rustc and everything they started.
    pub compile_cpu_secs: f64,
    /// Largest resident MiB of the compile processes.
    pub compile_peak_rss: u64,
}

/// What a row in the lanes reply stands for: a lane, or a background job a chat session runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowKind {
    #[default]
    Lane,
    Job,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneRow {
    pub lane: String,
    /// `job` for a background job a chat session runs, `lane` for a lane. An older daemon's rows read as `lane`.
    #[serde(default)]
    pub kind: RowKind,
    /// The name the spawn gave the lane. Absent when none was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The machine the lane runs on: the daemon's `machine.name`, or `local` when that is unset.
    #[serde(default)]
    pub host: String,
    /// The main checkout root of the lane's cwd, which a linked worktree maps to its repository.
    /// Absent on a job row, a lane with no cwd and a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The cwd of the loaded session that owns the lane (its `session`), so a client can show the directory the lane's chat runs in. Absent on a job row, a lane whose owning session is not loaded, and a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
    /// Where the lane runs and why, as `placed=<machine or local> why=<why>`. Empty on a row an older
    /// daemon wrote.
    #[serde(default)]
    pub placed: String,
    pub parent: Option<String>,
    pub depth: u16,
    pub seat: String, #[serde(default)] pub tier: frank_panel_wire::LaneTier, // tier from its seat and parent; absent on an older daemon's row (reads `worker`)
    /// The playbook the lane's brief named, without its `.md`. Absent when the brief names none, and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<String>,
    /// The priority level the spawn named (`frank lane spawn --priority`). Absent when none was named, and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// The `[experiments.NAME]` experiment the lane was spawned under. Absent on an untagged lane and an older daemon's row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    /// The arm of the experiment the lane was spawned in. Absent on an untagged lane and an older daemon's row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm: Option<String>,
    /// The plan the lane was spawned under. Absent on an untagged lane and an older daemon's row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The lane id this lane revived, set on every revive whoever made it. Absent on a lane no revive made, and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revived_from: Option<String>,
    /// The lane that continues this one, when a revive or a resume made one: the daemon's successor
    /// (`Orch::successor_of`). A `task` wait follows it before it reads a settled child. Absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    /// Unknown-not-zero: `None` until the lane's first model call reports a row.
    pub model: Option<String>,
    /// The model the spawn named. Absent when none was named, and on a row an older daemon wrote.
    /// A CLI revive prefers it over `model` (the last-ran model, which a fallback may overwrite).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_model: Option<String>,
    /// The per-seat model grants a root chat or `frank lane spawn` set for this tree, by seat.
    /// Absent when none was set.
    #[serde(default, rename = "modelGrants", skip_serializing_if = "BTreeMap::is_empty")]
    pub model_grants: BTreeMap<String, String>,
    /// The lane's effective thinking level after clamping, as `ThinkingLevel::name()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// The approval mode the lane runs under, as `ApprovalMode::as_str()`. Absent when none was
    /// carried or on a row an older daemon wrote. A CLI revive copies it onto the new spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<String>,
    /// Whether the lane's READY is a handoff to its parent's gate. Absent on a row an older daemon wrote (reads `false`, Final).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub gate_handoff: bool,
    /// Whether the lane is a result check's box, see `LaneSpawn::result_check`. Absent on a row an older daemon wrote (reads `false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub result_check: bool,
    /// The lane's state. A word this build does not know arrives as `unknown`, never as settled.
    pub state: LaneState,
    /// The lane yielded while its children run: a `completed` row that is held has not settled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// Whether the lane's result reached its launcher, by the children ledger of the daemon that ran the lane. Set on a
    /// settled lane only; a row an older daemon wrote reads `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered: bool,
    /// The lane's grand total: input, output, cache reads and cache writes.
    pub tokens: Option<u64>,
    /// Prompt tokens the provider had not cached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// The reply's own tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Prompt tokens the provider served from its cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    pub cost_micros: Option<u64>,
    /// Percent of one core the lane's live child processes use: the lifetime average of each
    /// process (its CPU time over its age, from the daemon's process table), so it lags a burst.
    /// Absent while the lane is settled and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f32>,
    /// Resident memory of the lane's live child processes, in MiB, summed over the same groups.
    /// Absent when `cpu` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss: Option<u64>,
    /// What the lane's process groups cost over the daemon's samples, with cargo, rustc and their
    /// descendants counted apart. Absent on a remote lane, a lane nobody sampled and a row an
    /// older daemon wrote. `cpu` and `rss` above leave the compile part out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procs: Option<LaneProcs>,
    /// Bytes the daemon holds for this lane's chat: its session entries, the agent's context
    /// messages, system prompt and tool schemas. An estimate at the source, not a heap measurement.
    /// Absent on a lane with no chat in memory and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_daemon: Option<u64>,
    /// The daemon's physical footprint divided over the lanes running in it, in bytes. Absent on a
    /// lane that is not running and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_footprint: Option<u64>,
    /// The chat session whose `task` call spawned the lane. Absent on a lane an operator spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The last lifecycle word, for the operator: `spawned`, `running`, `settled`, `cancelled`.
    pub action: String,
    /// True for a lane that ended without finishing (failed, cancelled or out of budget, which
    /// includes a lane a daemon restart settled after it saved a session) so `frank lane revive`
    /// can continue it. A completed lane, a lane with no saved session and a mirrored lane read
    /// false.
    pub revivable: bool,
    /// True for a lane that may edit files, in its parent's checkout or, with a `branch`, in its
    /// own worktree. A row an older daemon wrote reads as false.
    #[serde(default)]
    pub write: bool,
    pub error: Option<String>,
    pub report: Option<String>,
    /// The workflow check's verdict, set once the lane settles. Absent on a lane not yet settled and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowVerdict>,
    /// Unix seconds when the lane settled. Absent on a lane not yet settled and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<u64>,
    /// Unix seconds when the lane was admitted. Null on a row an older daemon wrote.
    #[serde(default)]
    pub start: Option<u64>,
    /// Unix seconds when the lane ended: the same instant as `settled_at`. Null while the lane runs.
    #[serde(default)]
    pub end: Option<u64>,
    /// The state word the lane settled in: `completed`, `failed`, `cancelled` or `budget`. Null while the lane runs.
    #[serde(default)]
    pub outcome: Option<String>,
    /// The settle judge's tally over the brief's acceptance bullets, set once the judge scores the lane. Absent until then and on an older daemon's row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge: Option<JudgeTally>,
    /// Assistant messages the lane has produced, for the parent's `details.turns`.
    #[serde(default)]
    pub turns: Option<u64>,
    /// Tool calls the lane has started, for the parent's `details.toolCount`.
    #[serde(default)]
    pub tools: Option<u64>,
    /// The last tool call the lane started, for the parent's `task` card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<frank_types::LaneTool>,
    /// What the lane is doing now, from the daemon's activity derivation. Absent once the lane has
    /// settled, and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<frank_panel_wire::LaneActivity>,
    /// `LaneInfo.wait_reason`. Absent when the lane names no wait, and on a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_reason: Option<String>,
    /// The object a lane's `yield` submitted, so the parent's `<data>` block survives the move to
    /// a daemon lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    /// The model calls the lane made, so the parent can journal them under its own session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<frank_types::Call>,
    /// The lane's session file, once the lane has built its chat. A running lane's file holds what
    /// it has done so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PathBuf>,
    /// The branch a write lane commits to, `frank/lane/<id>` on the machine that runs it.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub branch: Option<String>,
    /// The last commit the branch was seen at; for a mirrored lane, the one its machine reported.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub head: Option<String>,
    /// The commit the lane's branch started on, recorded once at allocation.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub start_head: Option<String>,
    /// The head this lane reviews or verifies, when its spawn named one. Empty on a row an older
    /// daemon wrote.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub review_head: String,
    /// Present on a row that mirrors a lane running on another machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Box<crate::remote::RemoteRow>>,
    /// Unix milliseconds of the lane's last event, stamped by the daemon on every stream chunk, tool event and turn end; absent until the first event of this daemon's run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<u64>,
    /// The assistant text of the lane's message in progress, absent between messages. The lane view
    /// draws it as the reply streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<String>,
    /// The blocks of the message in progress and the running tool calls, absent when there is neither. A reply
    /// that returns one running lane's row carries it; the lane list and the panel feed do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<frank_types::LaneLive>,
    /// The lane is running and stalled. A local lane is stalled when it has no tool in flight, is not held
    /// in the yield loop, has had an event, and that event is older than `lanes.stallSecs`; or when its one
    /// open `task` wait has run that long and blocks on a child that reads stalled (mode `all`: the first
    /// stalled child the call names; mode `any`: only when every named child is stalled). Its `action` names
    /// that child. A mirror lane carries its host's flag while the host answers, and reads stalled once the
    /// host has been unreachable for `lanes.stallSecs`. `lanes.stallSecs` 0 turns the local flag off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stalled: bool,
    /// `stalled` without the blocked-wait clause above: the lane's own flag, which a parent's `task` wait
    /// returns a waited child on. A lane blocked on its own stalled children reads `stalled` but not
    /// `own_stalled`. Absent when false. A daemon older than minor 34 sends none, which reads false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_stalled: bool,
    /// True while the daemon's CPU sampler holds this lane's process groups stopped (SIGSTOP) under
    /// `lanes.laneCpuCapPercent`; it resumes them one sample later. A daemon older than minor 64 sends
    /// none, which reads false. Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub throttled: bool,
    /// Unix milliseconds the lane's open model request was sent. Absent when no request is open, and on a mirror lane.
    #[serde(
        default,
        rename = "inflight_since",
        skip_serializing_if = "Option::is_none"
    )]
    pub inflight_since: Option<u64>,
    /// Unix milliseconds the oldest tool call executing now started (`Counts.live.running`). Absent when
    /// no tool call is executing, and on a row an older daemon wrote. `last_tool` stays after a call ends;
    /// this is what tells a `task` wait a tool is still in flight.
    #[serde(default, rename = "tool_since", skip_serializing_if = "Option::is_none")]
    pub tool_since: Option<u64>,
    /// The tool call executing now at `tool_since`, with its name and arguments. Unlike `last_tool`, it is
    /// not left behind when a call from a concurrent batch finishes. Absent on an older daemon's row.
    #[serde(default, rename = "active_tool", skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<frank_types::LaneTool>,
    /// Bytes sent in the lane's open model request. Absent when no request is open.
    #[serde(
        default,
        rename = "inflight_bytes_out",
        skip_serializing_if = "Option::is_none"
    )]
    pub inflight_bytes_out: Option<u64>,
    /// Bytes received in the lane's open model request so far. Absent when no request is open.
    #[serde(
        default,
        rename = "inflight_bytes_in",
        skip_serializing_if = "Option::is_none"
    )]
    pub inflight_bytes_in: Option<u64>,
    /// Unix milliseconds of the open request's last received chunk. Absent until its first chunk, and when no request is open.
    #[serde(
        default,
        rename = "last_chunk_at",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_chunk_at: Option<u64>,
    /// The lane has an open model request with bytes sent, none received, and has waited past `lanes.stallSecs`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slow: bool,
    /// The lane has an open model request whose bytes sent exceed `lanes.bigRequestBytes`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub big: bool,
    /// False when `frank lane list` and the panel omit the row (it is past `lanes.keepSettled`); `frank lane show`
    /// still answers. Absent on an older daemon, which reads as true.
    #[serde(default = "listed_default")]
    pub listed: bool,
    pub budget: LaneBudget,
    /// The step a running lane is on. Absent on a lane that does not step, on one that is not running and on
    /// a row an older daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<frank_panel_wire::LaneStep>,
}

fn listed_default() -> bool {
    true
}

pub use crate::lane_revival::{NOT_RESUMED, RESTART_STOP, RevivalOutcome, restart_stopped};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum ServerMsg {
    Hello {
        id: u64,
        protocol: u32,
        /// The daemon's minor version within `protocol`. Absent from a daemon older than minor 1.
        #[serde(default)]
        minor: u32,
        /// The optional features the daemon offers beyond the major's baseline. Absent from a
        /// daemon older than minor 1, which offers none.
        #[serde(default, skip_serializing_if = "Capabilities::is_empty")]
        capabilities: Capabilities,
        /// M5 reservation: echoes the machine name the client sent in `Op::Hello`. Default
        /// unset, never read from HOSTNAME, never written to a session file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    Attached {
        id: u64,
        session: Box<SessionSnapshot>,
        /// The session's header, serialized as the first line of its session file. Absent when the
        /// daemon has no header to hand.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<serde_json::Value>,
        /// The session's build warnings (a broken rule file among them), shown once by the attaching
        /// client. Absent from a daemon before minor 86, which reads empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    Ok {
        id: u64,
    },
    Event {
        event: AgentEvent,
    },
    TurnStarted,
    /// The turn that ended, under the id `Status` named while it ran and the `prompt` reply names
    /// for the turn it started, so a client attached before another client's turn ended can tell
    /// that turn's end from its own.
    TurnEnded {
        turn: String,
        error: Option<String>,
    },
    /// The session's live status, broadcast to every attached client when it changes. It names the
    /// session because a command another client runs (`/new`, `/switch`) moves this connection to a
    /// different session id under it. It is not a reply, so it carries no id.
    Status {
        session: String,
        status: SessionStatus,
    },
    /// A `prompt` or `steer` that carried a `clientId` landed as `message`, with that id echoed
    /// back. It arrives immediately before the `event` that carries the same user message, so a
    /// client retires the row it drew optimistically and draws this message in its place. A
    /// submission the daemon could not match to a user message is never echoed: a steer the turn
    /// never drained, or an expanded `/skill:` line whose text no longer reads as it was sent. It
    /// is not a reply, so it carries no id.
    Submitted {
        #[serde(rename = "clientId")]
        client_id: String,
        message: Message,
    },
    /// The session's steering and follow-up queues after a client changed them, oldest first. It
    /// goes to every attached client except the one whose command changed the queues, which
    /// already holds the result, so each other client draws the same queued rows.
    Queue {
        steers: Vec<String>,
        #[serde(rename = "followUps")]
        follow_ups: Vec<String>,
    },
    /// One chunk of a `!` bash run's output, broadcast to the session's attached clients while the
    /// run is in flight. The finished run arrives in the `bash` reply's `data`.
    Chunk {
        text: String,
    },
    /// Answers `Op::Sessions`: one row per descriptor the daemon holds, loaded or not.
    Sessions {
        id: u64,
        sessions: Vec<SessionRowView>,
    },
    /// Answers `Op::SessionsPrune`: how many descriptors left the daemon.
    SessionsPruned {
        id: u64,
        removed: usize,
        /// Why the session database was not shrunk, when its backup is missing or stale.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reclaim_refused: Option<String>,
    },
    /// Answers `Op::Rpc`: the stdio mode's reply to one `RpcCommand` line.
    Rpc {
        id: u64,
        response: RpcResponse,
    },
    /// Answers `Op::Journal`: the session as its raw JSONL entry lines (M5 reservation). `at` is the byte
    /// offset the lines start at, 0 for the whole session; a daemon older than minor 33 sends no `at`.
    Journal {
        id: u64,
        lines: Vec<String>,
        #[serde(default)]
        at: u64,
    },
    /// Answers `Op::Checkout`: this daemon's checkout of the repository.
    Checkout {
        id: u64,
        path: PathBuf,
    },
    /// Answers `Op::LaneFetch`: the ref the lane's branch now sits at here, and its head commit.
    LaneFetched {
        id: u64,
        lane: String,
        reference: String,
        head: String,
    },
    /// Answers `Op::LaneLand`: the lane that landed and the head commit it landed at.
    LaneLanded {
        id: u64,
        lane: String,
        head: String,
    },
    LaneSpawned {
        id: u64,
        lane: Box<LaneRow>,
        /// Lines the spawn says before the row, such as a revive that started from a branch tip because its worktree was gone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    LanesRevived {
        id: u64,
        outcomes: Vec<RevivalOutcome>,
    },
    Lanes {
        id: u64,
        lanes: Vec<LaneRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold: Option<String>,
    },
    Owner {
        id: u64,
        lanes: Vec<String>,
    },
    LaneSent {
        id: u64,
    },
    /// Answers `Op::LaneServices`: the running `persist` services, or the one the call stopped.
    LaneServices {
        id: u64,
        services: Vec<crate::commands::lane_services::ServiceRow>,
    },
    /// Answers `Op::Board`: the parent session's board after the call, in creation order.
    Board {
        id: u64,
        tasks: Vec<frank_lanes::board::View>,
    },
    /// Answers `Op::Boards`: one row per parent session, with that board's tasks.
    Boards {
        id: u64,
        boards: Vec<frank_lanes::board::Snapshot>,
    },
    /// Answers `Op::Playbooks`: one row per playbook, in load order.
    Playbooks {
        id: u64,
        playbooks: Vec<crate::commands::playbooks::PlaybookRow>,
    },
    /// Answers `Op::Approvals`: the pending tickets the daemon's journal holds for the session, after the call.
    Approvals {
        id: u64,
        tickets: Vec<crate::commands::approvals::ApprovalRow>,
    },
    /// Answers `Op::Msg` with one receipt per recipient the hub resolved.
    Receipts {
        id: u64,
        receipts: Vec<MsgReceipt>,
    },
    /// Answers `Op::MailInbox` with the mail the drain returned, oldest first.
    MailInbox {
        id: u64,
        messages: Vec<MailMessage>,
    },
    /// Tells every attached client the daemon is waking the idle session because background jobs
    /// settled. The wake turn that follows carries these messages to the model; it is not a reply
    /// to a request, so it carries no id.
    Wake {
        messages: Vec<Message>,
    },
    /// Asks the attached clients to answer a question the session's agent put to the user through
    /// its `ask` tool. Answers come back as `Op::Answer` with the same `ask` number. `id` is the
    /// tool call id the picker is answered under, the same across re-raises of the same question.
    /// A daemon older than minor 14 sends no `id`, which reads as empty.
    /// It is not a reply to a request, so it carries no request id.
    Ask {
        ask: u64,
        #[serde(default)]
        id: String,
        questions: Vec<Question>,
        other_label: String,
        /// The fx preset a preview card loops over the picker. Absent on an ask that is not a preview.
        #[serde(default)]
        preview: Option<String>,
    },
    /// The ask numbered `ask` is settled: a client answered it, the session left the daemon, or an
    /// attach re-raised its question under a new ask number. A turn ending does not settle an ask.
    /// A client that still shows it drops it. It is not a reply to a request, so it carries no id.
    AskClosed {
        ask: u64,
    },
    /// Answers `Op::Asks`: one row per ask waiting for an answer.
    Asks {
        id: u64,
        asks: Vec<AskRow>,
    },
    /// Answers `Op::Inbox`: the items the call touched, or the open items for a list.
    Inbox {
        id: u64,
        items: Vec<InboxItem>,
    },
    /// Answers `Op::Schedule`: recurring lane schedules.
    Schedules {
        id: u64,
        schedules: Vec<crate::commands::schedule::Schedule>,
    },
    /// Answers `Op::Agents`: one row per hub agent the daemon holds.
    Agents {
        id: u64,
        agents: Vec<AgentPresence>,
    },
    /// Answers `Op::StartChat`: the session id of the project's standing chat.
    ChatStarted {
        id: u64,
        session: String,
    },
    /// The end of a `/btw` side question, which runs beside a turn and so cannot answer the
    /// command that started it. Carries no id, as `Ask` and `Wake` do not.
    Btw {
        outcome: BtwOutcome,
    },
    /// Answers `Op::Refresh`: one row per attached interactive chat of the targeted sessions.
    RefreshReport {
        id: u64,
        chats: Vec<ChatBuild>,
    },
    /// Tells an attached interactive chat to restart onto the installed build. It is not a reply to
    /// a request, so it carries no id.
    RefreshBuild,
    /// Tells an attached interactive chat its look files moved, so it re-reads them now instead of at
    /// its next `chat.lookPollMs` tick. Not a reply, so it carries no id.
    LookChanged,
    /// Tells an attached interactive chat that the daemon dropped `missed` events for it because its
    /// queue was full. The connection stays open: the client refetches its session snapshot and carries
    /// on. It arrives before the next event this connection does get. Not a reply, so it carries no id.
    Resync {
        missed: u64,
    },
    /// Answers `Op::Reload`: the outcome the daemon decided on. A started reload's cancel or refusal
    /// arrives later on the same connection as an `Error` with this id.
    ReloadReport {
        id: u64,
        outcome: ReloadOutcome,
    },
    /// Pushed to every subscriber just before the daemon execs onto `build`, the build it moves to. It
    /// is not a reply to a request, so it carries no id.
    Reloading {
        build: String,
    },
    /// Answers `Op::Pause`: `held` is the number of running lanes it left to finish.
    Paused {
        id: u64,
        held: u32,
    },
    /// Answers `Op::Resume`.
    Resumed {
        id: u64,
    },
    /// Answers `Op::Awake` with the daemon's sleep hold after the action.
    Awake {
        id: u64,
        #[serde(flatten)]
        state: AwakeState,
    },
    /// Answers `Op::Status`: the one running daemon, not a session.
    DaemonStatus {
        id: u64,
        #[serde(flatten)]
        status: DaemonStatus,
    },
    /// One panel document, pushed to a connection that sent `Op::Subscribe`. Carries no id: it is
    /// not the answer to a request. A connection that asked for `patches` gets one as its first
    /// document and a `FeedPatch` after it; any other connection gets one on every change.
    Feed {
        state: Box<PanelState>,
    },
    /// What changed in the panel document since the last `Feed` or `FeedPatch` this connection was
    /// sent, for a connection that sent `Op::Subscribe` with `patches`. Carries no id.
    FeedPatch {
        patch: Box<PanelPatch>,
    },
    Error {
        id: Option<u64>,
        /// M5 reservation: a channel client switches on this code. `message` is for a human.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<ErrorCode>,
        message: String,
    },
    /// A session-wide warning raised during a turn. It answers no request and does not fail one: a
    /// headless client ignores it, and an interactive client draws it.
    Warning {
        message: String,
    },
}

impl ServerMsg {
    /// The op word this message answers: the command's name for an `Rpc` reply, and the message's
    /// own word for the rest. A transport refusal names it, so a refused record says which reply it was.
    pub fn op(&self) -> &str {
        match self {
            ServerMsg::Rpc { response, .. } => &response.command,
            ServerMsg::Hello { .. } => "hello",
            ServerMsg::Attached { .. } => "attached",
            ServerMsg::Ok { .. } => "ok",
            ServerMsg::Event { .. } => "event",
            ServerMsg::TurnStarted => "turn_started",
            ServerMsg::TurnEnded { .. } => "turn_ended",
            ServerMsg::Status { .. } => "status",
            ServerMsg::Submitted { .. } => "submitted",
            ServerMsg::Queue { .. } => "queue",
            ServerMsg::Chunk { .. } => "chunk",
            ServerMsg::Sessions { .. } => "sessions",
            ServerMsg::SessionsPruned { .. } => "sessions_pruned",
            ServerMsg::Journal { .. } => "journal",
            ServerMsg::Checkout { .. } => "checkout",
            ServerMsg::LaneFetched { .. } => "lane_fetched",
            ServerMsg::LaneLanded { .. } => "lane_landed",
            ServerMsg::LaneSpawned { .. } => "lane_spawned",
            ServerMsg::LanesRevived { .. } => "lanes_revived",
            ServerMsg::Lanes { .. } => "lanes",
            ServerMsg::Owner { .. } => "owner",
            ServerMsg::LaneSent { .. } => "lane_sent",
            ServerMsg::LaneServices { .. } => "lane_services",
            ServerMsg::Board { .. } => "board",
            ServerMsg::Boards { .. } => "boards",
            ServerMsg::Playbooks { .. } => "playbooks",
            ServerMsg::Approvals { .. } => "approvals",
            ServerMsg::Receipts { .. } => "receipts",
            ServerMsg::MailInbox { .. } => "mail_inbox",
            ServerMsg::Wake { .. } => "wake",
            ServerMsg::Ask { .. } => "ask",
            ServerMsg::AskClosed { .. } => "ask_closed",
            ServerMsg::Asks { .. } => "asks",
            ServerMsg::Inbox { .. } => "inbox",
            ServerMsg::Schedules { .. } => "schedules",
            ServerMsg::Agents { .. } => "agents",
            ServerMsg::ChatStarted { .. } => "chat_started",
            ServerMsg::Btw { .. } => "btw",
            ServerMsg::RefreshReport { .. } => "refresh_report",
            ServerMsg::RefreshBuild => "refresh_build",
            ServerMsg::LookChanged => "look_changed",
            ServerMsg::Resync { .. } => "resync",
            ServerMsg::ReloadReport { .. } => "reload_report",
            ServerMsg::Reloading { .. } => "reloading",
            ServerMsg::Paused { .. } => "paused",
            ServerMsg::Resumed { .. } => "resumed",
            ServerMsg::Awake { .. } => "awake",
            ServerMsg::DaemonStatus { .. } => "daemon_status",
            ServerMsg::Feed { .. } => "feed",
            ServerMsg::FeedPatch { .. } => "feed_patch",
            ServerMsg::Error { .. } => "error",
            ServerMsg::Warning { .. } => "warning",
        }
    }
}

/// What `frank awake` and `frank status` report about the daemon's sleep hold. `held` is whether the
/// daemon holds a sleep assertion now, `lanes` the turns and lanes in flight, and `mode` the
/// configured `daemon.keepAwake` value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AwakeState {
    pub held: bool,
    pub lanes: u32,
    pub mode: String,
}

/// What `frank daemon status` and `frank host status` print, and the one row `Op::Status` answers
/// with. `uptimeSecs` is whole seconds since the listener bound, not since the process started,
/// and `sessions` counts every descriptor the daemon holds, loaded or unloaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatus {
    pub pid: u32,
    /// The build sha the daemon was compiled from, the sha `frank-daemon --version` prints.
    pub build: String,
    pub uptime_secs: u64,
    /// Milliseconds since the UNIX epoch when this daemon process started: a stamp that moves on every process start, including a same-pid re-exec. `0` from an older daemon that omitted the field, which means unknown.
    #[serde(default)]
    pub started_unix_ms: u64,
    pub socket: PathBuf,
    pub sessions: usize,
    /// Soft `RLIMIT_NPROC` in force on the daemon, which every child inherits. `0` when the daemon could not read it, or when an older daemon omitted the field.
    #[serde(default)]
    pub process_limit: u64,
    /// One row per configured `[machines.<name>]`: the state of the ssh forward to its daemon.
    #[serde(default)]
    pub forwards: Vec<crate::forward::ForwardRow>,
    /// Today's spend against `lanes.dailyMaxUsd` and `lanes.dailyMaxTokens`. None when neither is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_spend: Option<DailySpend>,
    /// The seat names the daemon's agent dir loads. A placed spawn of a seat not in this list is refused by
    /// that daemon as `unknown seat`. Empty from a daemon that omits the field.
    #[serde(default)]
    pub seats: Vec<String>,
    /// The daemon's effective `tools.approvalMode`. `None` from a daemon that omits the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    /// Whether the daemon's lane pool is on, `lanes.refill` as its last refill pass read it.
    /// `None` from a daemon that omits the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill: Option<bool>,
    /// Labels of the daemon's anthropic accounts, from the in-memory generation: labels only, never credentials. Empty from a daemon that omits the field.
    #[serde(default)]
    pub anthropic_accounts: Vec<String>,
    /// Each account's highest window percent from the daemon's last usage poll, one row per account label that poll read. Empty until a poll reads an account, and from a daemon that omits the field.
    #[serde(default)]
    pub account_usage: Vec<AccountUsage>,
    /// One forecast row per running capped lane and per capped lead's tree. Empty from a daemon that omits the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forecast: Vec<ForecastRow>,
    /// The programs this daemon's own process cannot resolve in its own PATH: `python3` (when it is missing or cannot
    /// import tomllib), `gh` and `git`. A daemon started by a service manager inherits that manager's PATH, not a login
    /// shell's, so a program on PATH in every shell can still be missing here. Empty from a daemon that omits the field.
    #[serde(default)]
    pub missing_tools: Vec<String>,
}

/// One subscription account's highest window percent from the daemon's last usage poll, the row of
/// `DaemonStatus.account_usage`. Labels and percents only, never credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsage {
    pub account: String,
    pub window_percent: f64,
}

/// One forecast row a running lane or a lead's tree reports to the CLI and the Usage tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastRow {
    /// "lane" or "tree"
    pub kind: String,
    /// lane id, or the lead's root lane id for a tree
    pub id: String,
    pub spent_usd_micros: u64,
    pub cap_usd_micros: u64,
    /// spend per hour over the lookback window, micro-dollars
    pub rate_usd_micros_per_hour: u64,
    /// seconds until the cap is reached at that rate; None when the rate is 0
    pub runs_out_secs: Option<u64>,
}

/// M5 reservation: machine-readable error kinds. `message` on `ServerMsg::Error` is for a
/// human and may change; clients branch on the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Busy,
    AtCapacity,
    UnknownLane,
    /// The client's `Op::Hello` named a protocol version this daemon does not speak.
    VersionMismatch,
    /// Reserved for a listener that is not the local socket. The daemon binds only the local
    /// socket and never sends it.
    Unauthorized,
    /// The op is in the wire but not in this daemon's build yet.
    Unsupported,
    /// A spawn named a repository this daemon's `[repos]` settings do not map, or named text that
    /// is no remote URL. The daemon never falls back to another checkout.
    RepoUnmapped,
    /// A spawn named a commit the daemon's checkout does not hold and could not fetch. The daemon
    /// never falls back to `HEAD`.
    BaseMissing,
    /// A spawn named a machine that is not in `[machines]`.
    MachineUnknown,
    /// A spawn named a machine whose daemon did not answer. The lane never runs here instead
    /// unless `remote.fallbackLocal` says so.
    MachineUnreachable,
    /// A remote spawn started from a working tree with uncommitted changes. The message names the
    /// paths.
    DirtyTree,
    /// A spawn resumes the session of a lane that runs on another machine. The lane stays there:
    /// a revive here would run it on this machine with the history it built elsewhere.
    RemoteLane,
    /// The daemon refused an over-cap record and the chat falls back to a fresh session. Sent only
    /// to a peer whose hello minor is 11 or more, since an older client cannot decode the code.
    RecordTooLarge,
}

impl ErrorCode {
    /// The code a wire word names, for a message that carries its code as a prefix.
    pub fn from_word(word: &str) -> Option<Self> {
        [
            Self::Busy,
            Self::AtCapacity,
            Self::UnknownLane,
            Self::VersionMismatch,
            Self::Unauthorized,
            Self::Unsupported,
            Self::RepoUnmapped,
            Self::BaseMissing,
            Self::MachineUnknown,
            Self::MachineUnreachable,
            Self::DirtyTree,
            Self::RemoteLane,
            Self::RecordTooLarge,
        ]
        .into_iter()
        .find(|code| code.word() == word)
    }

    /// The code's wire word, as `frank` prints it before the message.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::AtCapacity => "at_capacity",
            Self::UnknownLane => "unknown_lane",
            Self::VersionMismatch => "version_mismatch",
            Self::Unauthorized => "unauthorized",
            Self::Unsupported => "unsupported",
            Self::RepoUnmapped => "repo_unmapped",
            Self::BaseMissing => "base_missing",
            Self::MachineUnknown => "machine_unknown",
            Self::MachineUnreachable => "machine_unreachable",
            Self::DirtyTree => "dirty_tree",
            Self::RemoteLane => "remote_lane",
            Self::RecordTooLarge => "record_too_large",
        }
    }
}

/// Which slice of a transcript a reply carries: the entries from `first_index` up to the `before`
/// the request named, out of `total`. `older_bytes` is what the entries below `first_index` weigh on
/// the wire, so a client can tell how much history a further page would read. Built by
/// [`crate::window`]. The `mirror` reply names each windowed view with its own field: `window`
/// (`messages`), `controlWindow`, `rosterWindow`, `entriesWindow`, `branchWindow` and `forkWindow`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptWindow {
    pub first_index: usize,
    pub total: usize,
    pub older_bytes: u64,
    /// Whether a round Frank started is open just before the first assistant reply of a window of
    /// messages, or at the leaf when the window holds no reply. False for a window of anything else.
    /// Absent (false) from a daemon older than minor 80.
    #[serde(default)]
    pub round: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub id: String,
    pub model_id: String,
    /// The provider of the session's model, so a client can pick the same model without a mirror.
    #[serde(default)]
    pub provider: String,
    /// Whether the session runs a fallback chain. A client that starts a fresh session keeps the
    /// launch model and lets the chain choose, instead of pinning `model_id`.
    #[serde(default)]
    pub chain: bool,
    pub reasoning: bool,
    /// The wire word of the thinking level, from `ThinkingLevel::name()`.
    pub thinking: String,
    pub context_window: Option<u64>,
    /// What the session is doing as the client attaches, and the generation its mirror is built
    /// from.
    pub status: SessionStatus,
    pub messages: Vec<Message>,
    /// Where `messages` starts in the transcript. Absent from a daemon older than minor 10, whose
    /// `messages` is the whole transcript.
    #[serde(default)]
    pub window: TranscriptWindow,
    pub partial: Option<AssistantMessage>,
    /// The queued steers, oldest first, so an attaching chat draws the pending rows. Absent (empty)
    /// from a daemon older than minor 21.
    #[serde(default)]
    pub steers: Vec<String>,
    /// The queued follow-ups, oldest first, so an attaching chat draws the pending rows. Absent
    /// (empty) from a daemon older than minor 21.
    #[serde(default)]
    pub follow_ups: Vec<String>,
    /// The session's last `/btw` outcome that ended its side question: the answer, the failure or the
    /// cancel. A client whose queue dropped that broadcast applies it from here. Absent (`None`) from a
    /// daemon older than minor 53.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btw_last: Option<BtwOutcome>,
}

/// What one session is doing, as a client needs it: the state it shows, the turn in flight, and the
/// generation of the conversation the client's copy was built from.
///
/// The attach snapshot carries one, and `status` broadcasts a new one whenever it changes. The
/// generation is the reset signal. A client adopts the generation its snapshot carried and reads
/// every later one against it: a different generation means the conversation under this connection
/// was replaced, so the messages the client already applied describe a session it no longer holds,
/// and it reattaches to refetch the snapshot instead of applying the next event to a stale copy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub state: LiveState,
    /// The id of the turn running or waiting for a running slot, `None` when the session has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// Bumped each time the conversation is replaced under an attached client.
    pub generation: u64,
}

/// What a session is doing right now, in the three words a client shows. `Compacting` is a
/// compaction the daemon is running with no turn in flight; a compaction inside a turn is part of
/// that turn, so the session stays `Streaming` for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    Idle,
    Streaming,
    Compacting,
}

/// What a `/btw` side question ended with: its answer, the failure that ended it, or the user's
/// Esc. It reaches the chat as a broadcast, not as the command's reply. Each outcome names the side
/// question (`sc-xxxx`) it ends, so a client matches it to its card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BtwOutcome {
    /// One piece of a streaming side answer. The card stays running until `Answer`, `Failed` or
    /// `Cancelled` ends it.
    Delta {
        sid: String,
        text: String,
    },
    Answer {
        sid: String,
        text: String,
        cost_nano: Option<i64>,
    },
    Failed {
        sid: String,
        error: String,
    },
    Cancelled {
        sid: String,
    },
}

impl BtwOutcome {
    /// The `sc-xxxx` id of the side question this outcome ends.
    pub fn sid(&self) -> &str {
        match self {
            Self::Delta { sid, .. }
            | Self::Answer { sid, .. }
            | Self::Failed { sid, .. }
            | Self::Cancelled { sid } => sid,
        }
    }
}

// Section 2: the stdio RPC protocol lives in `protocol_stdio`; its types are re-exported here.
pub use crate::protocol_stdio::{
    MirrorParts, QueuedTexts, ResponseType, RpcCompaction, RpcHandoff, RpcModel, RpcResponse,
    RpcSessionState, StreamingBehavior,
};
