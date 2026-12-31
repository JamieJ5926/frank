# The daemon wire: landing a lane and the foreign root

This page documents the daemon wire's additions for a client that is another agent harness (a foreign
root). The wire's full version history is the doc comment on `PROTOCOL_MINOR` in
`crates/frank-rpc/src/protocol.rs`; this page covers minor 55 and its names.

## What a foreign root can now send

| Piece | Where it lives | Meaning |
|---|---|---|
| `Op::LaneLand { lane }` | `crates/frank-rpc/src/commands/lane_land.rs` | Lands the lane's branch through the daemon. The daemon always runs the lane's gate before it lands; the wire has no field that skips it. Wire form: `{"op":"lane_land","lane":"…"}`. |
| `Op::Close { session }` | `crates/frank-rpc/src/commands/close.rs` (`Cancel` in `cancel.rs` is the turn-only sibling) | Ends the named daemon session for good: cancels its running turn and unloads it, where `Op::Cancel` ends only the turn and leaves the session loaded. It is refused, and changes nothing, while the session has unsettled children: running lanes it owns, including a root chat's `task` children. Wire form: `{"op":"close","session":"…"}`. Answered by `ServerMsg::Ok`, as `Cancel` is. |
| `ServerMsg::LaneLanded { id, lane, head }` | `crates/frank-rpc/src/protocol.rs` | The reply to `lane_land`: the lane that landed and the head commit it landed at. Wire form: `{"msg":"lane_landed","id":…,"lane":"…","head":"…"}`. |
| `Hello.client_root` | `crates/frank-rpc/src/commands/hello.rs`, type `ClientRoot` in `protocol.rs` | The foreign harness's identity, `{"id":"<name>"}`, carried on the hello. Absent from a client that is not a foreign root. |
| `CAP_LANE_LAND` (`"lane_land"`) | `protocol.rs` | A daemon names it when it takes `lane_land`. |
| `CAP_ADAPTER_SCOPE` (`"adapter_scope"`) | `protocol.rs` | A daemon names it when it applies the policy of a hello's `client_root`. |

## The root is self-asserted

`ClientRoot.id` is the name the harness gives itself. Nothing on the wire proves it: any client can send any
id, including an empty one. Policy keyed on the id therefore has to hang on the connection (the socket or a
token), and the id is never the authority for a decision.

## Compatibility

- `PROTOCOL_MINOR` is 88. A peer of another major is refused at the hello, as before.
- `ServerMsg::Warning` (minor 88) is a session-wide warning a turn raised, such as the subscription-login notice. It answers no request and ends no turn. The chat draws it once. A raw client built at minor 87 does not skip an unknown top-level message, so it fails a turn that raises a warning; this is a known mixed-build follow-up, not covered by the minor bump.
- `undo` (minor 87, capability `undo` / `UNDO`) is the stdio command that puts back the files the session's last turn changed with `edit` and `write`. `redo` (default false) puts the turn's versions back instead, and so does a second `undo`. The reply carries `redone` and `lines`, one line of text per file. It needs an idle session. A client sends it only to a daemon whose hello names `undo`. The rules are in [tui.md](tui.md#put-files-back-with-undo).
- `ServerMsg::Attached.warnings` (minor 86) carries the session chat's build warnings, such as a broken rule file, once to the client that attaches, which shows them; a minor-85 daemon omits it and it reads empty. It adds no capability.
- `LaneRow.delivered` (minor 85) says the lane's result reached its launcher, by the children ledger of the daemon that ran it. It is set on a settled lane only, and a row from a minor-84 daemon reads `false`. It adds no capability.
- `Op::Approvals` (minor 84, capability `approvals`), `{"op":"approvals","call":{"type":"list"}}` or `{"type":"resolve","ticket":"<id>","approve":true}`, with an optional `session`. The reply `approvals` holds the pending tickets the daemon's own journal has for that session, after the call. A chat attached to a daemon on another machine answers through it; the chat never reads its local folder while attached to a peer.
- `Op::PutKbMap` (minor 83, capability `put_kb_map`) sends the text of the placing machine's research map to the machine it places a lane on, which writes it to `kb-received/MAP.md` in its own agent folder. A client sends it only to a daemon whose hello names the capability.
- `TranscriptWindow.round` (minor 80) says whether a Frank-started round is open at the window's first assistant reply (or at the leaf for an empty window); it defaults to false when omitted by a minor-79 daemon. It adds no capability.
- `PoolView.tally` (minor 81) carries running lanes by tier, waiting count, counts by machine, and finished/failed counts today; serde names are `leads`, `units`, `workers`, `waiting`, `machines`, `finishedToday`, and `failedToday`.
- `Op::ShipRelays` (minor 79, capability `ship_relays`) sends the local key holder's relay model rows to a named relay peer before `/attach MACHINE` moves a root chat there. Its optional model selects rows for the carried chat; omitting it ships the general relay rows. An older daemon without the capability cannot perform this shipment.
- A question may carry optional `read` (`{path, caption?}`), added at minor 78 (`ASK_READ_MINOR`): a file the page reads beside the question (md, markdown, html, htm, pdf, png, jpg, jpeg, gif, webp, svg). It folds into the inbox as a File attachment. The daemon omits `read` from a question sent to a peer whose hello names a minor below 78 (`ASK_READ_MINOR`), which gets the question without it.
- A question on `ServerMsg::Ask` and `AskRow` may carry optional `detail` (a short string) and `picture`
  (`{path, caption?}`), added at minor 77 (`ASK_DETAIL_MINOR`). An inbox attachment may carry optional
  `caption`, and an inbox row in the panel feed may carry optional `picture` (the first image attachment's
  path) and `pictureCaption`. Each is serde-defaulted and skipped when absent, so a client built with the
  fields reads an old ask or item as before. An older client refuses unknown fields on `Question`
  (`deny_unknown_fields`), so the daemon omits `detail` and `picture` from every `Question` it sends a
  peer whose hello names a minor below 77: that peer gets the same question, without both fields, on
  `ServerMsg::Ask` and on the `Asks` reply. A newer client reads a question without them as before.
- `observer` on the hello (minor 76) is set by a client that only follows a session, as the panel feed
  does: the daemon sends it no ask, does not count it as an attached client and does not let it hold a
  session loaded. Serde-defaulted and skipped when false; a minor-75 daemon ignores it and treats the
  connection as an interactive one. The page's chat reader (`crates/frank-panel/src/portal/daemon.rs`)
  sets it, so a chat it reads waits for an answer from the inbox instead of being answered with none.
- `lane_budget` (minor 73, capability `lane_budget` / `LANE_BUDGET`) is `{lane, budget, by}`: it sets the caps `budget` names on a
  lane and answers `ServerMsg::LaneSpawned` with its row, or only reads the row when it names none. `by` is the lane that
  asks, absent for the root and an operator. See [lanes.md](lanes.md#raising-a-lanes-budget).
- `playbooks` (minor 75, capability `playbooks` / `PLAYBOOKS`), `{"op":"playbooks","cwd":"<folder>"}` with an optional
  `name`. The `playbooks` reply holds one row per playbook a run in that folder loads (`name`, `about`, `origin` of
  `yours`, `project` or `builtin`, `path`); with `name`, only that one, with `body` and `file`. It only reads.
- `lane_services` (minor 73, capability `lane_services` / `LANE_SERVICES`), `{"op":"lane_services"}` with an optional
  `stop` of `OWNER/NAME`, lists the running `persist` services in that daemon's own job journals, or kills one's process
  group. The `lane_services` reply holds `services`, rows of `owner`, `name`, `pgid` and `command`: all of them, or
  the one it stopped. A client sends it only to a daemon whose hello names the capability.
- `reclaim_refused` on the `sessions_pruned` reply (minor 74) says why `sessions_prune` did not shrink the session
  database: its backup is missing or stale. The field is absent otherwise, and from a minor-73 daemon. A minor-73
  client ignores it.
- `session_lines` and the open target `carry` (minor 72, capability `session_carry` / `SESSION_CARRY`) move a chat to another
  daemon. The messages are in [sessions.md](sessions.md#moving-a-chat-to-another-machine). A client sends either only to a
  daemon whose hello names the capability.
- `viewed` on `subscribe` (minor 71) names the lanes whose reply text the client draws. The feed's lane rows then carry
  `streaming` for those lanes only; an empty list means none. A lane left out keeps `liveReplyTail` while it streams,
  empty when the text has no line to show. Without the field, and from a minor-70 daemon, every lane carries its text.
  To change the list, a client sends `subscribe` again; the whole document follows, so a lane it adds arrives with the
  text streamed so far.
- `reply_chars` on `subscribe` (minor 82), sent with `viewed`, asks for the end of each streaming reply `viewed` leaves
  out, for a client that draws it as a few rows. Those lane rows then carry `replyRows`, the last `reply_chars`
  characters of the text without its trailing whitespace. When the cut leaves a fenced code block open, the line that
  opened the block is put in front of them, and a cut inside a fence line moves to the next line. The field is 0 when
  absent, and then no row carries `replyRows`. A lane in `viewed` carries its whole `streaming` text and no `replyRows`.
  A daemon below minor 82 ignores the field, so a client that would set it leaves `viewed` out of the request to that
  daemon and reads every lane's `streaming`.
- `runningOrUnder` on `lanes` (minor 71) is sent by a daemon that lists a peer's lanes on its panel. It is a list of
  lane ids, the ones the sender mirrors (empty when it mirrors none). The reply then holds the running top-level rows
  and every row under those lanes, in any state, and a settled row under them carries no `lastTool` and no `data`,
  which no panel draws. A minor-70 daemon ignores the field and sends every row, and the sender filters them itself.
  Without the field the reply is as before. It is ignored with `lane`.
- `freeze` (minor 70, capability `freeze` / `FREEZE`) is the stdio command that shows, sets or lifts the session's edit limit: `op` is `show`, `set` with `dir`, or `off`, and the reply carries `dir`, the directory in force afterwards or null. A client sends it only to a daemon whose hello names `freeze`. A directory that does not exist changes nothing, a resumed session keeps the limit, a rewind does not lift it, and `set` is refused when `write` or `edit` runs on an ssh host. The limit applies to the edit and write tools only, not shell commands, eval code or started lanes.
- `inbox_rows` on `subscribe` (minor 69), sent with `patches`, asks for an inbox change as rows. The `feed_patch`
  then holds `inboxRows`: `open`, `urgent`, `items` and `settled` (each `drop`, the ascending indexes to remove from
  the held list, then `at`, the ascending indexes in the resulting list where `rows` are inserted; empty fields are
  omitted), and `replies`, the whole list, only when it changed. Without the flag, and from a minor-68 daemon, the
  patch holds the whole `inbox` section.
- The lane row's `live` (minor 68) carries what a lane is producing now: `message`, `blocks` (`thinking`, `text`
  and `tool` entries of the message in progress) and `running` (the ids and start times of the executing tool
  calls). The one-lane `lanes` reply carries it, and so can any other reply that returns one running lane's row,
  such as the `LaneSpawned` reply to a model change; the lane list and the panel feed do not. `lanes.liveBytes`
  bounds the block bytes, and `streaming` still carries the reply text. A minor-67 daemon omits it.
- `interactive` on an open request (minor 48) and on an attach request (minor 49) is set by the chat screen. A held session recorded under
  `printProfile` that an interactive open reaches moves to `activeProfile` as a staged switch; a print run
  that continues the session sends no flag and keeps the recorded profile. A minor-47 daemon ignores the flag.
- A client sends `lane_land` only to a daemon whose hello names `CAP_LANE_LAND`. For any other daemon,
  `LaneClient::land` returns the refusal from `lane_land_refusal` and sends nothing but the hello.
- A client that holds a `client_root` sends it on every hello it makes, so every op reaches the daemon
  under the root. It sends no op to a daemon whose hello does not name `CAP_ADAPTER_SCOPE`: the client
  returns the refusal from `adapter_scope_refusal` and sends nothing but the hello, so a root's policy is
  never skipped in silence.
- `client_root` is a serde-default, skipped-when-absent field. A daemon that predates minor 45 reads a
  hello carrying it as the same hello, because the hello struct has no `deny_unknown_fields`. A client
  that is not a foreign root sends the same bytes it always sent.
- Both capability names are declared but not yet named in `protocol::served()`: a daemon names them
  only once it serves the op and applies the root's policy. Until then no daemon answers `lane_land`.

## Client entry points

- `LaneClient::land(lane)` returns the landed head. The daemon gates the lane before it answers, so the
  answer waits as long as the daemon takes: only the hello is bounded by the call's timeout. A retry after a
  timeout would land the branch twice, so the call does not time out on the answer.
- `Client::hello_as(root)` in `crates/frank-rpc/src/client.rs` sends the hello with a `client_root`;
  `Client::hello()` is `hello_as(None)`.

## Channel sessions

The channel router opens each channel session with `approval_mode` always-ask (`request` in
`crates/frank-chan-router/src/client.rs`). The gate holds a tool call for an approval only when no per-tool
policy decides it first: a per-tool `allow` runs that tool unasked under always-ask. So a session opened
with always-ask for an untrusted sender must be built with no per-tool allow and no permission hook that
allows; the router relies on it. The daemon half that builds the session is a later unit and is not in
this build. The gate's own tests are `a_per_tool_allow_runs_under_always_ask` and
`always_ask_holds_or_refuses_every_tool_name` in `crates/frank-agent/src/safety_gate.rs`.

## Reaching another daemon

`frank --endpoint tcp://IP:PORT daemon ps` and `frank --endpoint tcp://IP:PORT daemon attach NAME` read the sessions of another machine's daemon. The address is that daemon's `daemon.listen` setting ([settings.md](settings.md)), which is empty by default, so the daemon opens no TCP port. The client connects over TCP (`TcpClient` in `crates/frank-rpc/src/client.rs`) and presents the host token in its hello: `FRANK_HOST_TOKEN` when that variable is set, else the token file in `daemon.dir`. The daemon checks the token on a TCP hello only; the local Unix socket is trusted already.

An endpoint command never starts a daemon: a refused connection is an error. `--endpoint` on any other command is refused by name. Running a prompt (`-p`) against another daemon is not in this build.

## The stdio modes: `--mode rpc` and `--mode acp`

`frank --mode rpc` reads JSONL commands on stdin and writes one response or one event per line on stdout. It is the session `frank daemon rpc` opens with no flags: a new session on the running daemon, or, with `--fork <PATH|ID>`, a copy of the named session (the parent's history, model and todo list under a new id; the parent file is not changed, and `--session-dir` names where it is looked up; [sessions.md](sessions.md)). If the start fails, the copy and every file beside it (todo list, write lease) are removed when the open was never written to the daemon or the daemon refused it, and kept when the open was written with no answer; a successful open keeps them. `--approval-mode` goes with the open, so the session holds the calls that mode holds; the stream shows a held call's `tool_execution_start` and no prompt for it. The flags that limit the agent and cannot reach that session (`--read-only`, `--no-tools`, `--allow` with any value but `all`, `--tools`, `--exclude-tools`, `--read-root`, `--no-builtin-tools` and `--plan`) are refused with exit 2 before anything is opened, because the daemon builds the session's tools from its settings: ``frank: `--mode rpc` cannot honour `--tools`: the daemon builds the session's tools from its settings``. `--mode acp`, `frank acp` and `frank daemon rpc` refuse the same flags, and `frank daemon rpc` also refuses `--approval-mode` with any value but `yolo`. Every other flag the start does not read (`--session`, `--continue`, `--session-id`, `--no-session`, `--name`, `--model`, `--allow all`, `--no-mcp` and the like) changes nothing, and one stderr line names them: ``frank: `--mode rpc` ignores these flags: --name, --model``. The command lines and their replies are the ones the sections above describe. It excludes `--print` and any subcommand, and it ends when stdin ends.

When a turn of the session ends with an error, `--mode rpc` also writes `{"type":"turn_ended","turn":"<turn>","error":"<text>"}`. `turn` is the turn's id, the one a `prompt` reply names in `data.turn`, and `error` is the failure's text. A turn that ends without an error writes no such line. The line also appears for a turn another client started on the same session. An `error` that starts `Auto-compaction failed: ` means the run finished and was saved, but the compaction after it failed. The command exits 1 when a turn it followed ended with an error, and 0 when stdin closes with every turn ended cleanly.

`frank --mode acp` serves the editor protocol on stdio, the server `frank acp` runs. It takes the same `--model` flag and reads its own records from stdin.

## `get_entries` and `since`

`get_entries` with `since` set to an entry id returns the entries after the entry with that id; without `since` it starts at the first entry. A `since` matches only an entry whose top-level `id` is a string and whose `type` is one of `message`, `model_change`, `thinking_level_change`, `compaction`, `branch_summary`, `session_info`, `label`, `request_envelope`, `call`, `bash_execution`, `goal`, `brief_amend`, `fixed_context_note`, `system_prompt`, `custom_message`, `custom`, `profile_applied` or `experimental_context_notes`; an entry of any other type cannot be resumed after, including the `profile_changed` and `prewalk_pass` entries Frank itself writes. A `since` that matches no resumable entry returns the whole list. In every case the reply is windowed by the request's paging limits, and its `window` says where the returned entries sit in the whole list.

## ACP client

Status: exists
Owner: frank-acp-client

`frank acp-client [--cwd DIR] [--agent-command CMD] PROMPT` starts an external ACP agent and sends it one prompt. The default agent command is `hermes acp`. The client runs the agent as a child process with stdin and stdout piped and stderr inherited, then sends newline-delimited JSON-RPC 2.0 over those pipes in this order: `initialize`, `session/new` with the absolute `--cwd` directory (default the current directory), and `session/prompt` with the prompt text.

While the prompt runs, the agent sends `session/update` notifications. Only the `agent_message_chunk` text is the answer, and thought chunks and other updates are ignored. A request from the agent to the client gets the JSON-RPC error -32601, so the agent never blocks on the client.

The command prints the joined answer text to stdout and the stop reason (for example `end_turn`) to stderr. A JSON-RPC error response, or the agent exiting before it answers, makes the command fail with the error's message.

The wire is ACP protocol version 1. It is verified against hermes-agent 0.21.0. The client does not serve ACP; the editor-side server is `frank acp` above.

## `lane.spawn` and its `priority` field

The spawn request is `Op::SpawnLane`, wire form `{"op":"spawn_lane",…}`, defined in `crates/frank-rpc/src/commands/spawn_lane.rs`.
Its optional `priority` field names one `[priority.<level>]` table from settings (`urgent`, `high`, `normal`, `low`, `background` by default). The daemon refuses a level no table defines, and names the valid ones. For an accepted level it sets `BUILD_PRIORITY` in the new lane's shell to that level's `build` value (`normal`, `high` or `skip`), so the lane's own build-slot calls rank as that table says. A request without `priority` sets no `BUILD_PRIORITY`. `frank lane spawn --priority LEVEL` sends it.

The lane row a roster lists carries the level as `priority`, absent when the spawn named none. A revive (`frank lane revive`, an auto revive) passes that level on to the revived lane's spawn, so the revived lane keeps its level.

Its optional `approvalMode` field carries the approval mode (`always-ask`, `write`, `project` or `yolo`) the lane runs under. A placed spawn sends the placing machine's effective mode — an explicit per-spawn override, else the mode the cwd's settings layer resolves there — so the peer lane runs like a local one instead of under the peer's own builtin. Absent, the daemon's own settings apply, as before. `Op::Status` answers with `approvalMode` and `anthropicAccounts` (labels only, never credentials) so `frank host status` can name those differences per peer.

## `lane_move`: a running lane to another machine

`Op::LaneMove { lane, machine, session }`, wire form `{"op":"lane_move","lane":"…","machine":"…"}`, defined in `crates/frank-rpc/src/commands/lane_move.rs`. The daemon stops the running lane and continues it on `machine` as a new lane (see [lanes.md](lanes.md)). `session` is optional; when it is sent, a lane another session owns is refused. The answer is `ServerMsg::LaneSpawned` with the new lane and any warnings, or an error that carries the refusal. It waits for the old run to end and the new one to start. A daemon names `lane_move` (`LANE_MOVE`, minor 67) when it takes the op; a client checks `lane_move_refusal` before it sends it.

The old lane ends `cancelled` with the error `moved to <machine> as <successor>` (`frank_types::moved_reason`), and a wait on it follows the successor.

## Not in this page

The daemon's admission policy for a foreign root (per-root lane and spend caps, allowed project roots,
the `--shared` gate) and the handler for `lane_land` are a later unit. That unit also refuses a land whose
gate returns a FAIL verdict, and it must validate and bound the `client_root` id where the daemon reads the
hello, since the id is self-asserted (see above). Neither is in this build.
