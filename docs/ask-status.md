# `frank status --asks`

`frank status --asks` prints the project's asks: one row per issue of the milestone named by `gate.statusMilestone`, and one row per chat ask typed since the start date. Read-only: no model call, no stored copy, no setting. Each column comes from the record named here, written by the writer named here, by the rule named here.

| column | record | writer | rule |
|---|---|---|---|
| ask, issue row | the milestone's issue: `gh issue list --json number,title,state,stateReason,createdAt,body` | GitHub | one row per open and closed issue |
| ask, chat row | the user's typed message in the chat's session folder, labelled `ask`, `complaint`, `question`, `decision` or `other` in `session_messages` (`chat_asks`, `crates/frank-archive/src/session_archive/chat_asks.rs`); a `question`, `decision` or `other` message that opens as a picker answer or is a round Frank started, or whose first line is tool output (a box-drawing row or `Compiling `), a `[settings]` notice, a bare link or a bare `ok`, is not an ask (`is_ask_message`, `crates/frank-archive/src/session_archive/asks.rs`); the failure classifier's prompt, bare or after a recall block, is not a typed message at all (`program_prompt` in `asks.rs`, and its rows already stored are removed by `REMOVE_ROUNDS`), and an `acknowledgement` is none | the archive's labeller, `crates/frank-archive/src/session_archive/asks.rs` | typed messages since the start date, folded to one row per ask by the rules under "One row per chat ask"; a carried ask of a chat file with such a message, whose words no message has, is a row of its own (`recorded_asks`, `crates/frank-session/src/session/store.rs`, written by `save_ask`, `crates/frank-daemon/src/registry/asks.rs`) |
| asked last | the issue body's `(last YYYY-MM-DD)`; a chat row's newest message time | GitHub; the archive | the latest valid date in the body; the local day of the newest message, or of the carried record when no message of the row has its words |
| state | the linked lanes, the carried record's phase and note, the `status` of the `user_asks` rows that hold a chat row's messages, the issue's `stateReason` | see the rows above | the state rules below |
| started | the earliest `started_ms` of the linked lanes: the archive's `lane_runs`, and the daemon's row for a running issue lane | the archive; the daemon | first linked lane to start |
| landed | the newest linked lane's `landed_sha` and `landed_at_ms` | the archive's landing writer | the newest landed linked lane |
| on his machine | whether that landed commit is in the installed build | git: `rev-list` of the installed build | `yes`, `no` or `unknown` |
| cost | the archive's `tree_costs` of the linked lanes, with each daemon row's `cost_micros` | the archive; the daemon | the larger of the archive and daemon sums of each transcript |

The start date is the local day after the earliest `createdAt` among the issues whose text names `(last <date>)`. No date is written in the code. With no such issue, no chat row is listed and the note says so.

Linked lanes. An issue's lanes are those whose brief names it (`issue_lanes`, `crates/frank-archive/src/session_archive/issue_lanes.rs`). A chat row's lanes are those whose brief has an `ask: N` line naming one of the `user_asks` rows that hold its messages (`ask_lanes`). A bare `ask: N` names issue N, not that ask, when N is an issue of the milestone and the lane started after that issue was created. An issue's running lane is found from the daemon before the archive reads its transcript, by the same brief rules (`#N`, or a bare `ask: N` the lane started after); a chat row's lanes come from the archive only. A lane also links to a chat row when its brief's first `ask: ` line (one that names no issue `#N` outside quoted words), or a message sent to a running lane after its kickoff with `provenance` `injected` (a `Root:` relay), which counts only for runs already started when it was sent; a child's kickoff is no relay, quotes the user's words in double quotes, curly quotes or backticks, the quoted text is at least 16 characters, and a typed ask the user sent before the lane started contains it exactly, with no folding of case or spaces (`word_lanes`). A relay's quotes are matched when the archive takes it in, not when the command runs: each archive pass (`relay_links`, `crates/frank-archive/src/session_archive/relay_links.rs`) reads the messages archived since its last pass and records in the table `relay_link` only the ids of each quoting relay and the typed messages it repeats, with their `entry_id`s (no message text). The typed messages are the user's typed text only: the failure classifier's prompt ("Classify why this coding lane ended without landing its work", bare or after a recall block) is a program prompt and never a typed message here. The table written before that rule was dropped once and refilled from the whole archive by the archive pass (`drop_old_relay_link`, `relay_fill.typed_filter`). The command joins those ids to `session_messages` for the relay's current text, file and time, reads the relay's quotes from that text, and looks for them in the chat's current messages, so a redacted, dropped or rehydrated row is read as it is now; a redaction drops the link rows of the redacted message on either end. So a relay shows once a pass has run after it. The first pass over an old archive fills the table for every relay and typed message in the archive, in writes of at most 10,000 quoting relays each. A typed ask that a `user_asks` row holds links through that row, as before. A typed ask no row holds (an ask the labels above name, with no row yet) links to the chat row whose words are its words, so that row shows the lane's state and start.

One row per chat ask. A repeated or reworded ask is one row, with the newest words and date and the `user_asks` ids of every message in it:

- Messages that hold the same `user_asks` rows are one row.
- A row whose `user_asks` rows are all held by another row is folded into that row. The newer of the two words and date shows: when the folded row is the newer, it takes its words and date, and its record is its own unless that record is done, else the other row's record, and it counts as answered only when both rows are, so an open older ask is never done because a newer part of it was closed. Rows that only overlap, neither holding all of the other's, stay two.
- Rows whose words differ only in case or whitespace are one row.
- A carried ask is in the row of the message with its words, also when that message is not the row's newest.
- A carried ask whose note is `joined open ask <id>` keeps its own row, and its state is the state of the ask with that id in the same chat, through every further join. Its own `done` only says that its work went to that ask, so the row's state is that ask's.

The carried record of a row is the one its newest words stand for: the last changed record with those words, or the ask it joined. A record of earlier words does not count, except the older row's record that a fold keeps (the bullet above), and neither does a joined record whose target is not in the chat.

## States

An issue row, first match wins:

1. Closed as completed on GitHub: `done`. An open issue is never `done`, and neither is a closed issue that was not completed.
2. A linked lane is running: `running`. When every running lane has stalled: `stuck: <lane> stopped responding`.
3. A branch lane newer than the last landing stopped: `stuck: <reason>`, with `newer work: ` in front when an older landing exists.
4. A landing with no newer branch work: `part landed, not finished`. The `on his machine` column says whether the landing is installed.
5. No linked lane: `not started`, or `unread: the session archive could not be read` when the archive is unread.

A chat row, first match wins:

1. The carried record is `done`, and not because it joined another ask: `done`.
2. A linked lane is running: as issue rule 2.
3. The record is blocked or paused: `stuck: <its note>` (or `blocked` or `paused`); waiting on you: `stuck: waiting for your answer`.
4. Linked lanes exist and a reply answered the ask (rule 6), and every linked job ended with its report: its outcome is `yielded`, `read-only`, `verdict`, or `pushed-elsewhere` with no branch. Then `done`. A job with no recorded outcome, or one that is blocked, failed, cancelled or ready, is not. Exception: a build request (its first verb is `build`, `implement`, `fix`, `ship`, `land`, `merge`, `patch`, `write`, `add`, `change`, `make` or `deploy`, after a lead-in such as `can we`, `please`, `ok` or `we should`) whose linked jobs are all `read-only`, `verdict` or `yielded` stays as below, since no writer built it. Otherwise: as issue rules 3 and 4.
5. The archive is unread: `unread: the session archive could not be read`. An unread row is not stuck: its lanes were never read, and the summary counts it as `unread`.
6. A reply answered the ask in the chat: `done`. Every `user_asks` row that holds the message has the status `done` (its outcome is `addressed`), the message is the newest one of each such row, the reply that closed the row was sent at or after the message, and no carried record is open. An older message with other words that shares a done row reads `no job on record`. An outcome of `missed`, `parked` or `addressed-or-parked` leaves the status `open`, so it is not an answer.
7. Otherwise, an open record with no linked lane included: `no job on record`.

`stuck: stopped` means the user stopped the ask (Esc or `frank daemon cancel`); a turn cut by anything else leaves the ask open.

A chat ask answered in the chat reads `done` with the time it was asked in `asked last`; its `started` and `landed` are `-`, since no job did it. `no job on record` stays only for a chat ask with no linked job that no reply is recorded as answering, or whose carried record is still open. Job briefs rarely name the chat ask they serve, so a job can have worked on such an ask without the table knowing. A reply is recorded as answering only messages labelled `ask` or `complaint` (`crates/frank-archive/src/session_archive/ask_outcomes.rs`), so an answered `question`, `decision` or `other` message still reads `no job on record`.

## Output

The first line counts every row (`N asks: a done, b part landed, c running, d stuck, e not started, f no job on record`), so the counts add up to the rows. The table lists every row, newest first, asks with no job on record included. `frank status --asks --json` holds every row: `issue` is null for a chat row, and `title` carries its full words.

The chat rows are read from the folder the chat writes its sessions to: the `sessionDir` (flag, env or setting) when one is set, resolved against the folder the command runs in, else the project's root folder under the sessions directory. Carried asks are read only from the chat files in that folder that hold an ask message (one labelled as the row above says) typed since the start date, as the archive names them; no other file there is opened. So a carried ask of a chat with no such message, or with none the archive has read and labelled yet, is not in the table, and when the archive's chat asks cannot be read no carried ask is. A named chat file that cannot be read, in its plain or its compressed form, is named in a note, and its carried asks drop out of the table with that note.
