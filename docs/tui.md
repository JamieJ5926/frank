# TUI

The chat's terminal interface. This page covers its keys.

## Keys and keybindings

Three keys expand and fold the chat transcript's blocks. Each one calls a named action.

| key | action id | opens | default |
|---|---|---|---|
| `ctrl+x` | `app.tools.expand` | both thinking blocks and tool bodies (flips both together) | ctrl+x |
| `alt+x` | `app.thinking.expand` | thinking blocks only | alt+x |
| `alt+z` | `app.tools.expandBodies` | tool and error bodies only (not thinking) | alt+z |

The keys above are the defaults from `assets/config/keybindings.toml` (lines 9-11), and you can rebind them there.

With `chat.design = "redesign"`, the right end of the busy row names the key that goes to the newest message: the first key bound to `app.chat.scrollBottom`, so `ctrl+end latest` by default. An unbound action draws no such cue. On a row too narrow for both cues, it is left out before the interrupt cue.

`chat.expandThinking` in [settings.md](settings.md) sets whether thinking blocks start expanded; `alt+x` flips the live view and does not write that setting.

The `/resume` picker (`alt+0` or typed `/resume`) has one more key: `ctrl+n` (`app.session.newTab`) opens the highlighted row's session in a new terminal tab, through `chat.newTabCommand`, and does not switch this chat. `/tab [label or session id]` opens a session or a registered chat the same way, with no argument it opens the session the side panel shows or else this chat's own. When that session is a root tile in the side panel, its tile leaves the panel's view and the other tiles stay. The program starts without waiting: the chat prints one line that it started, or why it could not start. If the program then exits with an error, the chat prints one warning line with its stderr. With `chat.newTabCommand` empty the line names the command to type by hand, `frank --session <id>`. With no argument, `/tab` moves a registered root the side panel shows out of the panel once its program has started; the panel leaves any other session alone. The side panel's composer takes `/tab [label or session id]` too, in a registered root's tile: it runs the same opener, and the view hides with its last tile once the program started, the draft staying when it did not. When the view closes, the keys go back to the main input. In `frank panel` and `frank --tab`, where no chat takes it, the tile says `frank --session <id>` instead.

## Resize and scrollback

A resize erases the frame drawn at the old size and draws the whole screen again at the new one; while the native surface is open the terminal redraws it, and the chat writes the erase only when it next draws on the tty. Frank never clears scrollback: with `chat.tuiMode = "regular"` it erases only the visible screen, so what was there before the chat stays. It finds the old frame by the cursor, which the terminal moves along with the frame, so a screen that grows wider or taller leaves no copy of the chat in scrollback.

A shrink can leave one. The terminal moves rows into scrollback before Frank learns of the resize, and Frank cannot take them out without clearing all of it: a shorter screen pushes its top rows there, and a narrower screen in a terminal that re-wraps lines, such as tmux, turns each row wider than the new screen into two and pushes as many rows off the top. Each such shrink therefore leaves the frame's top rows, the startup block among them, in scrollback once more, at their old width. The alternate screen (`chat.tuiMode = "fullscreen"`) keeps no scrollback and has no copies.

## Reading and selecting while the transcript changes

While you are scrolled up, the text at the top of the view stays there when the terminal is resized, the side panel changes the transcript's width, or a block above it is expanded, folded or grows. A table row counts as one line of text however many rows it wraps onto, and the place is taken once and kept across width changes until you scroll or that entry changes, so narrowing and widening again returns to the same row. At the bottom the view keeps following new text. `/back` after `/catchup` returns to the text that was at the top when `/catchup` opened, and follows the bottom again if the view was following it then.

A new or switched session, a `/tree` move, `/rewind`, `/cls` or a compaction drops the saved place. A child view saves its own place and loses it when you leave that child.

A mouse selection stays only while it is on the text it was made on. When rows above or inside it move or change, Frank clears it.

## Agents lane chat shortcut

Press `alt+/` (`app.chat.agentsChatSplitToggle`) to toggle the terminal side panel's Agents and Home lane chat split. Rebind or unbind the action in `<agent dir>/keybindings.toml`. The lane chat footer shows the first resolved shortcut followed by `split chat`; it leaves out the hint when the action is unbound. The split keeps the Agents list beside the open chat only when the panel is wide enough; when the docked body is narrower than `panel.wideCols` but the wide column would fit, the shortcut widens the panel the same way `alt+w` does. On Home it covers only the AGENTS area below the rule, with RUNNING, ACCOUNTS, QUEUE, DEVICES and WAITING full width above it; there, Esc in the chat returns focus to the agent list and the chat stays open, and Esc on the list closes it. See [Agents lane chat layout](panel.md#agents-lane-chat-layout) and [Panel settings](settings.md#panel).

## Child sessions in the main transcript

The side panel's Agents rows open a lane in the panel column, and the main transcript keeps the root chat: Enter or a click on a lane, worker or reviewer row opens it there (see [panel.md](panel.md)). The one deliberate way into a child in the main transcript is the chat's child keys, which replace the transcript with that child's session, read-only, and show `viewing a child` on the input line:

| key | action id | does |
|---|---|---|
| `alt+a` | `app.chat.childList` | lists the children the chat can open, as a notice |
| `alt+n` | `app.chat.childNext` | opens the next child in the transcript |
| `alt+p` | `app.chat.childPrev` | opens the previous child in the transcript |
| `alt+u` | `app.chat.childBack` | returns to the parent child or the root chat; with no child open it does nothing |

The same moves are `/child list`, `/child next`, `/child prev`, `/child back` and `/child open <id>`. Esc goes back one level too, and returns the root chat when no child is open. The keys are the defaults from `crates/frank-chat-input/src/keymap/child_*.rs`.

## Child result cards

The message that delivers results to the model opens with an instruction to resume its work. The chat does not draw it: a finished child shows as its card alone, and a failed one says so on the card. One line stays above the cards when a report starts with `BLOCKED`: that report line, or for several children `BLOCKED <n> background jobs have settled.`

A settled child's result draws as a card: a header row (child, agent, status, duration, a verdict badge and the time), then the first `hubCardLines` rows of its text ([assets/themes/default.toml](../assets/themes/default.toml), 3 by default) and a row that counts the rest. `ctrl+x` shows the whole text.

The model gets only a pointer to the report (`read agent://<id>`). The chat reads the report itself from the child's session file, which the children ledger beside this chat's session names, and draws it in the card. A reopened session reads it the same way. A forked or cloned chat has no ledger for the children it inherited, so the chat follows the session's record of what it was forked from, at most 8 links, to the ledger that names the child. It only follows a parent saved in the same directory, so a chat forked from another project's session shows the pointer. The ledger read is always that of the session the chat shows now, after `/resume`, `/new` or an `alt+q` jump as much as at the start. While the chat runs on a peer machine (`/attach`) that session is no file here, so its cards show the pointer; cards drawn before a move to or from a peer keep what they show. A child that ran more than once (a revived child, or one a restarted daemon adopted again) shows the pointer too: its runs share one session file, so the chat cannot tell which report a card stands for. In an opened child view, the cards of that child's own children are read through the ledger beside the child's session. The report is on the screen only: it is not saved in this session or sent to the model. A card holds at most 64 KiB of it. When the report cannot be found, the card shows the pointer text. With `chat.taskTailMaxBytes` at `0` an idle chat does not look for reports; it does while a reply runs.

A text longer than that also gets a headline, one bold row under the header, folded or expanded. It is the text's first sentence that says something, taken as written with no model call, without its markdown marks, and cut after a whole word with `…` when it is wider than the card. These are passed over: headings (also a bold line with no full stop), rules, tables, code, JSON and tag lines, a lead-in ending in `:`, a one-word sentence such as `Done.`, a line holding only a verdict, commit ids or paths, and a seat canary such as `SEAT-REVIEWER`. A text with nothing else, and a text that fits the card, draws no headline. Selecting the card copies the text without the headline. The rule is `headline` in `crates/frank-fmt/src/headline.rs`.

## Shell lines

`!cmd` runs `cmd` in the chat's folder and adds its output to the model's context. `!!cmd` runs it and leaves the output out.

A line that ends in one `&`, such as `!cmd &`, starts a background job: the chat prints `Started background job job-N` and takes input again, and the job runs until it ends or reaches `bash.maxTimeoutSecs`. While it runs it has a row under RUNNING on Home ([panel.md](panel.md)). A line that ends in `&&` or `\&`, and `cmd & wait`, run in the foreground.

## Session picker

| key | action id | does |
|---|---|---|
| `alt+0` | `app.chat.sessions` | opens the `/resume` session picker without stopping a running reply |

The list shows a person's chats, standing chats included. Lanes, forks, sessions in a lane worktree, print runs never prompted in the chat, and old one-message program runs matched by the listed machine prompts (in `crates/frank-session/src/session/listing.rs`) are hidden. The `Reply with` probes are hidden only when written before `origin` was recorded (2026-12-17). Typing filters the list. Enter switches to the highlighted session and puts the typed draft in the input history, so Up brings it back; Esc closes the picker and puts the draft back; over a `/tree` label or custom-summary prompt, Esc gives the prompt its text back, and the draft returns when the prompt is answered or left. A session whose file was deleted shows `no session with id` (the same error the sidebar Sessions row gives), the chat stays on its session and the draft stays in the input. If the daemon still holds that session, it refuses the switch with `no session with id <id>` before binding; the chat stays where it was and the draft sends there. During a reply Enter can switch only to a session the daemon already holds; any other session gives `session is busy: switch_session needs an idle session`, and the reply keeps running in the chat.

The picker and the recent chats popup also open while a `!` command runs: `alt+0`, `alt+q`, or `/resume` sent from the input. The daemon takes no other request then, so a local chat reads this machine's session files itself. When the list cannot be read, as in a chat attached to another machine's session during a `!` command or after its connection fails, no picker or popup opens and a line says why (`chats could not be listed: ...`). An open picker keeps its rows and shows that line on its hint row. An empty list only ever means there is no other chat.

While a `/compact` or another idle command holds the chat's connection, the daemon refuses a listing at once as busy: a local chat lists from its own session files with the states unknown, and a chat attached to another machine shows `chats could not be listed`. Other requests sent then still run after the command, in order.

## Harness turns fold in classic

In the classic look (`chat.design = "classic"`), each result in a turn the harness started keeps its own card, at most four rows high. An agent result keeps its coloured rail, name, state, verdict badge when present and time, followed by up to two rows of the report and a hint if more is hidden. A background job keeps its frame and status, with room for two rows of output or one row and a hint. Mail pointers share one card. A reminder can open the turn with just one line. The opener shows the turn's tool count when nonzero (`foldTools` or `foldToolsOne`). A harness message's card (see [Advisor notes and harness messages](#advisor-notes-and-harness-messages)) is not a tool call: the count leaves it out, and a folded turn still draws it.

Tool calls keep their usual folded cards. A tool being written or running keeps one live row with its pending glyph, kind, arguments and writing or tail note. In a user's own turn the running card keeps its live tail and wait progress. `ctrl+x` expands thinking blocks and tool bodies together; press it again to fold both back. `alt+z` toggles tool and error bodies alone and leaves thinking unchanged, while `alt+x` toggles only thinking blocks. Otherwise thinking starts as `chat.expandThinking` sets it. Frank's reply text stays visible either way.

A turn belongs to the message that opens it. A harness message opens a turn when no turn is open; one that arrives mid-turn joins it. A message the user types opens the user's own turn, also while a harness turn runs, and nothing in that turn folds, so a notice that lands in the middle of the user's turn does not fold the reply. Output of the user's own slash commands (`push_notice` and `push_status`, errors the user asked about) is never part of a harness turn. A turn ends with its agent run. A session replay draws the same turns: a delivered batch or a harness message opens one, a user message closes it, and a reply whose stop reason ends the turn closes it. The redesign draws every row as it always did.

In the classic look, when Frank has answered the newest message the user typed and replied again since, and that answer has scrolled wholly above the view, the first row of the transcript shows `↑ Answered above: <first line of the question>`. Its colour is `jumpToLatestColour`, like the `↓ Jump to latest message` cue. A press on the row, or `ctrl+home`, goes to the answer; a second `ctrl+home` goes to the first row as usual. A harness round or notice is never the question, and a reply that answers a later round (a `/loop` or plan run after a failed prompt) does not answer the prompt before it. The row is cut short to the left of a float HUD, and it gives way to `↓ Jump to latest message` when that cue has the only row. A new message clears the row. A chat with no notices, the redesign, lane tiles and child views never show it.

## Stopping a reply

The interrupt key (`app.interrupt`, `escape` by default) stops a running reply on its second press. The first press leaves the reply running and shows `Escape again to stop` in the busy row, naming the key you bound; a second press within `chat.cancelConfirmMs` (2000 ms) stops the reply. Any other key, or the end of that time, clears the first press. `chat.cancelConfirmMs = 0` stops on one press. The same two presses stop a `!` command, a compaction, and a reply that waits on an `ask` picker.

One press still closes an open popup, list or lane view, denies a waiting approval, and ends a running `/btw` or `/issue` side question, and only that: a reply, a `!` command or a compaction running beside it still takes its two presses. An approval that opens after the first press takes the `again to stop` hint off the row, since the next press denies the call. Beside a `!` command or a compaction the daemon may not take the question's cancel until that ends, so the card closes at once and the model may still finish the unseen answer. A stop that does not come from the key, such as a command that stops the reply or a cancel from the daemon, needs no second press.

## Recent chats popup

| key | action id | does |
|---|---|---|
| `alt+q` | `app.chat.recentChats` | opens a small popup of this project's recent chats, over the chat |

When `app.chat.agentCancel` is bound to the same key as an opener above, the Agents cancel key wins while the Agents column is focused with an empty input and the cursor on an agent row; under the default bindings `alt+q` and `x` are different keys, so the popup always opens.

The popup lists up to nine chats, newest first, from the same list as `/resume`. Each row shows the age of its last message, what the chat is doing (`idle`, `running`, `queued` and so on) and then a number and the title. The open chat's row says `current` before its state; a new chat with no message yet is not listed, and neither is an open chat older than the nine listed. The highlight starts on the newest other chat, so `alt+q` then Enter goes back to the chat you used before.

- `1` to `9` jump to the chat with that number at once, so these digits are never filter text.
- Up and Down move the highlight, and Enter jumps to the highlighted chat. On the open chat's own row it only says `already on this session`.
- Any other text filters the rows, as in the session picker, and a row keeps its number.
- Esc closes the popup and puts the draft back.

A jump is the session picker's switch: the draft goes to the input history, and a reply running in the daemon keeps running in the chat you left. A jump chosen while a `!` command, an extension command or a compaction runs happens when it ends, and a line says so (`switching to alpha when the command ends`; during a `!` command it is drawn above the output). Choosing another chat replaces the waiting one, and the line says which it replaced. Cancelling the command makes the jump at once. During a reply you can only jump to a chat the daemon already holds. With no other chat in the project, the key shows a notice and opens nothing. While a `!` command runs, the daemon answers no other request from this chat, so the chat reads the list from the session files itself and each row's state reads `unknown`; on a peer daemon, whose files are not on this machine, the key says `busy, try again when the command ends`. `chat.pickerMaxVisible` limits how many rows show at once. `/hotkeys` lists the key, and `<agent dir>/keybindings.toml` rebinds it.

## Limit edits with `/freeze`

`/freeze <dir>` limits the edit and write tools to one directory for this session. The other file tools that pass the same check, such as `ast_rewrite`, are limited with them. `/freeze` shows the limit, and `/freeze off` lifts it. A directory named `off` is written `./off`.

- A path is judged by where the write lands, so `..` or a symlink that leads out of the directory is refused.
- The limit applies from the next tool call, also during a turn. A resumed session keeps it, and a rewind does not lift it. The newest setting, `off` included, also survives `/rewind`, `/fork` and `/clone` followed by a resume.
- A directory that does not exist is an error and changes nothing.
- `/freeze <dir>` is refused when the `write` or `edit` tool runs on an ssh host, because the limit only covers files on this machine.
- The seat's write scope and the sandbox rules still apply first (see [tools.md](tools.md#seat-write-scope)).

`/freeze` is not a sandbox: it does not cover shell commands, eval code or the lanes the chat starts. To confine shell commands, use `sandbox.mode` (see [settings.md](settings.md#keys)).

## Put files back with `/undo`

`/undo` puts back the files the last turn changed with its `edit` and `write` calls and prints one line per file: `restored`, `recreated` (the turn removed it), `removed` (the turn created it) or `skipped` with the reason. A second `/undo`, or `/undo redo`, brings the turn's changes back. Typed during a reply it waits for the reply to finish, as `/rewind` does.

- A turn is everything the chat did from one message until it was idle again, so a message you send while a reply runs belongs to that reply's turn. A turn that changed no file does not count: `/undo` then acts on the last one that did. It goes back one turn, not further.
- A file that changed after the turn's last edit is left alone and named. So is a file that something else changed between two of the turn's edits, a shell command such as a formatter included, because going back would lose that change.
- A file over `read.snapshotMaxBytes` is named and left alone, because no version of it is kept.
- Not covered: changes made by shell commands, eval code, other tools (`ast_rewrite`, a `snapshot` restore), archive members, SQLite rows, the lanes the chat starts, and `edit` or `write` on an ssh host. The output says so. Folders the turn created stay.
- The conversation does not change, so the model still believes its edits are there; `/rewind` moves the conversation back. The model has to read a restored file again before `write` replaces it.
- The record is kept per session in the agent directory's scratch folder, so `/undo` works after a daemon restart. A chat made by `/fork`, `/clone` or `/branch` starts with none.

`frank session cmd <id> /undo` does the same from a shell.

## Rules card

A rule interrupt (a `rule-interrupt` custom message) draws as one card where it happened, titled `Rule <name> stopped the reply`, and from the rule's second stop `×<count> Rule <name> stopped the reply`. The count is over the loaded chat: after a resume that loads only the newest window it starts there, and paging up numbers the cards again from the oldest one loaded. It also folds into the Rules card whatever `panel.rulesCard` says, for the side panel. The chat draws the Rules card only for rules an advisor note named with a `RULE:` line: a bordered box titled `Rules` with one row per such rule, in the order each first fired; with `panel.rulesCard` off, or with no such rule, the chat draws no box. A row reads the rule's name, `×` and its count, then the matched text of its newest fire, decoded from the `Matched:` line. The card folds to `panelRulesCardMaxRows` rows; its width stops at `panelRulesCardMaxCols`, and its border takes `panelRulesCardBorder`. `ctrl+x` expands it, and each rule's body then draws under its row. The Rules tab of the side panel (see [panel.md](panel.md#tab-mode)) lists the same rows.

## Decisions card

The same rule interrupt also folds one line into a second card, the Decisions card, so a check made by a regex or by code is visible beside a decision the model made and is never taken for one. A rule fire's line reads `code <rule>: the reply was cut and the rule's reminder sent`. Each decision-model call the session archive records writes its own line, `decision <question>: <answer> p=<probability> <model> <latency>ms $<cost> -> <effect>`, read from the `decision_calls` rows whose timestamp falls between the session's first and newest message (see [sessions.md](sessions.md)), so a decision made after the newest message draws once the next message lands. On local session replay the window starts at the session's first message, and compacting the conversation does not move that start; retaining archived calls does not restore older conversation messages. The card is drawn when `chat.showDecisions` is on, which it is by default; with it off the chat draws the Rules card only and `frank decide list` still prints every recorded call. A caller that names no effect, or a provider that reports no charge, leaves that part of the line out rather than filling it with a guess.

## Pasted images

A pasted image's transcript card is sized by `chat.pastedImageMaxCols` and `chat.pastedImageMaxRows` (see [settings.md](settings.md)). How the thumbnail is drawn follows the terminal, decided once per process by `image_cap()` in `crates/frank-tui/src/image_cap.rs`:

- **kitty**: outside tmux, when `TERM` names kitty, or when `KITTY_WINDOW_ID` is set and `TERM` does not name a 256-colour terminal. The thumbnail is transmitted once and placed with kitty's Unicode placeholders (`crates/frank-tui/src/kitty_image.rs`), so it scrolls, clips and redraws with the transcript.
- **half-block**: iTerm (`ITERM_SESSION_ID` or `TERM_PROGRAM=iTerm.app`), and any other terminal whose `COLORTERM` is `truecolor` or `24bit` or whose `TERM` contains `256color`. Inside tmux kitty is never chosen. Each cell draws `▀`, its upper pixel as the foreground and its lower pixel as the background, so the thumbnail is at most twice `chat.pastedImageMaxRows` pixels tall.
- **placeholder**: no colour support found; the transcript draws one dim `[image]` line.

A kitty card falls back to half-block when it has no PNG bytes or its grid does not fit the placeholder limit. Whether Tern takes kitty placeholders is unverified.

## Heading marks

`headingMarksFrom` in [assets/themes/default.toml](../assets/themes/default.toml) sets the lowest heading level that draws its `#` marks. The default is 7, one above the deepest level the markdown parser reads (6), so no heading draws `#` marks. Set it to 1 to restore marks on every level, or to 3 to mark `###` and below.

## Markdown marks

A reply reads Markdown marks as CommonMark does, with a few exceptions for literal text in prose:

- `***text***` is bold and italic.
- A backslash before ASCII punctuation usually draws the punctuation alone, so `\*stars\*` shows `*stars*`. A backslash before a letter or digit stays, as in `C:\dir` or `\d+`. Inline code and fenced code keep every backslash.
- In prose, Frank keeps the backslash before a Windows drive-path component that starts with `.` or `_`, as in `C:\_build\.cache`. It keeps `\.` in a `^`-anchored regex after a class escape such as `\d`, as in `^\d+\.log$`. It also keeps a standalone `\;` after `find` and `-exec` or `-execdir` on the same line, as in `find . -exec echo {} \;`.
- A standalone dunder name such as `__name__` or a call such as `__init__()` keeps its underscores. Ordinary emphasis such as `__Note:__` still draws as bold.
- A link's title, as in `[text](url "Title")`, and the `<>` around a destination are not part of its target.
- A line of three or more `-`, `*` or `_`, spaces between them or not, is a rule.
- `1)` opens a numbered list, as `1.` does, and keeps its `)`.

## Tables

A pipe table in a reply draws as a grid when every column can keep its longest word whole, counting at most 10 cells of a longer word. Columns take cells from the widest first, and only a word longer than 10 cells is broken.

In a chat too narrow for that, such as one beside the docked side panel, each table row draws as a record: one `Header: value` line per column, wrapped lines indented, and a blank line between records. A table with no body rows yet, as while a reply streams, shows its header as `a | b`. A scrolled-up chat keeps its place when a resize changes a table above it between the two layouts. The layout is in `crates/frank-tui-chat/src/chat/table.rs`.

## Code in block quotes

A fence opened in quote text draws as a code block, with every character and space of its lines as written and only the quote's `>` marks taken off. The block has no quote rail, like a table in a quote. It ends at its closing fence or at the first line with fewer `>` marks than its opening line, and a reply still streaming draws the unclosed fence as code.

## Task card pinned above the input

While a `task` call of this chat has a running child, its card is drawn pinned in a strip under the transcript and above the queued messages, the status row, the approval row and the input, however far the transcript is scrolled. The transcript does not draw that card meanwhile, and it returns to its place when every child has settled. Running is read from the chat's live child roster, not from the tool call, which returns at once. A resumed chat therefore pins nothing for children that finished while it was closed. A `task wait` card on the same children stays in the transcript. After a daemon restart nothing updates the card of the `task` call that spawned a child, so a `task wait` card on that child is pinned in its place. The old card is then unpinned even when it also shows a child that the wait left out.

Several running cards share the strip, oldest first. A pinned card stands clear of the block above it as a card in the transcript does: `transcriptGap` blank rows in the classic look and one blank row in the redesign, between two pinned cards too, because a pinned card draws several rows. In the transcript the redesign leaves no blank row only between two compact blocks: a tool card of one row, or a thinking block of its name and one row under it. A card or block that draws more stands clear of its neighbours. These blank rows count towards the strip's rows. They are left out where one would cut a card that fits without it, would take the only row a card still has, or would leave a cut strip under two card rows. The strip takes at most `approvalMaxRows` rows ([assets/themes/default.toml](../assets/themes/default.toml), the same cap as the approval row's arguments) and at most half of the rows left beside the input and the other rows. A longer strip ends in the `approvalMore` row that counts what it left out. When fewer than two rows are left for it, the card stays in the transcript. `ctrl+x` expands the pinned card as it does in the transcript.

The strip has limits. Its rows are outside the transcript, so a click on a child's row there does not open it and its text is not selected with the mouse. The Agents rows still open the child. A lane tile, a read-only child view and the native surface (`chat.nativeSurface`) pin nothing. Pinning adds no timer: the strip redraws when a child's update arrives.

`chat.pinTaskCard` ([settings.md](settings.md), default `true`) set to `false` pins no card: every task card stays in the transcript.

## Messages between agents

When two lanes of this chat message each other, the transcript shows one dim line, `<from> to <to>: <first line>`, cut to the width. Each lane is named by its label, or by its id when it has none. `ctrl+x` or `alt+z` shows the full text. More than three messages in a row, with nothing else drawn between them, fold into one line with a count and the newest message. A message that arrives while a reply streams lands above the text being written, and one that arrives during a `!` command lands under its output.

- The lines are on the screen only. The model never sees them, the session file does not hold them, and a compaction, a resume or a reload draws the transcript without them. Messages sent before the chat opened are not shown.
- Mail to the root chat, and mail the root sends, is not shown here. Mail to the root keeps its own pointer rows.
- A message the hub did not deliver is not shown here. The IRC tab lists it.
- Only this chat's lanes count: its `task` children, the lanes under them, and the lanes started with `frank lane spawn` that belong to this session. The daemon names only the directory of the session a `frank lane spawn` lane belongs to, so these lanes are left out while another loaded session shares this chat's directory. A name that a lane of another chat has too is also left out.

`chat.agentMessages` ([settings.md](settings.md), default `true`) set to `false` shows none.

## Ask picker

The `ask` picker draws the question, the numbered options and a help row above the input box. When the rows run short the question gives way until every option shows. When the options cannot all show beside it, the question keeps up to half the rows, plus any rows the whole options leave unused, and a count such as `(3/8)`, the theme's `selectScrollFormat`, says where the cursor stands; a picker with fewer than four rows has no room for the count.

A batch of questions also shows a numbered overview with each prompt and its recommended option, if it has one. Only the focused question has selectable options; answering it advances the focus. The terminal drops the overview when it would displace the focused picker. A single question needs no overview.

After the options comes the free-text row, labelled `otherLabel` in [assets/text/tools-agent.toml](../assets/text/tools-agent.toml). An ask with an empty label takes no typed answer and has no such row; the `preview` tool's is one, so its card offers only `approved` and `rejected`. A single-choice question with no options keeps the row.

The help row is the theme's `askHelp`. An ask with a preview card puts `askApproveHelp` and `askDenyHelp` before it, naming the keys bound to `app.approval.approve` and `app.approval.deny`; an unbound action is left out. The preview card is drawn only when the picker has 8 rows or more. Below that the preset is named under the question. When only one row is left for the question, the name follows it in brackets if that leaves the question whole or at least half the row, and is dropped otherwise; with no question row there is no name.

## Advisor notes and harness messages

An advisor note draws as a card titled `Advisor: 1 note` or `Advisor: N notes`, one item per note. A `DO NOW:` line makes its item's action, which is drawn `Do now: <action>` first when the card is expanded, and `RULE <n>:` lines carry the label `Rule <n>`. A note with `RULE:` lines goes into the Rules card instead (see [Rules card](#rules-card)).

A message Frank writes for the model draws as a card under its title, its text as the items: `Playbook reminder`, `Finish check`, `Verify check`, `Language server errors`, `Compaction skipped`, `Stopped at the pause limit`, `Sent back by the second look` and, for a reminder that carries no list, `Todo reminder`. The context-size line is titled `Context size`, an ask answer `Ask`, a settings change `Settings changed`, the second look's verdict `Second look`, and any other custom message draws under its type's name. A round Frank starts on its own for an ask (see [project-chat.md](project-chat.md)) draws as a card titled `Round` with its round line first, `Frank is going on with: … (round N)`, and it opens a turn of its own. Closed, every note card is one row: its first item's `DO NOW` action or first line, cut to the width, with `(ctrl+x: Expand)` after it when anything is hidden. In any reply, the `json` hand-over block of a plan or goal round (`done`, `summary`, `next_steps`, `evidence`, `blocked`) draws as one row in its place: `Next: <first next step> · 12 more`, `Done: <first sentence of the summary>`, or `Needs you: <question>` in the normal text colour. `ctrl+x` replaces the row with the question when there is one, the summary and the numbered next steps. While the block is being written the row reads `Writing the round note…`. Any other `json` block, and a note that is cut off or does not parse, draws as written. A chat that joins a reply part-way outside a round shows the text as it arrives and draws the row when the reply ends. Only the drawing changes: the stored reply keeps the block. A rule interrupt draws as a card titled `Rule <name> stopped the reply`, its body the text the rule matched and then the rule body. Closed, it shows the body's first line; `ctrl+x` opens the whole body.

In the terminal chat, Frank's other notices draw as note cards too: `Command not run` for a refused `!` line, `Model refusal`, `Length limit`, `Compaction`, `Fixed context`, `Handoff`, `Branch summary`, `Results` for the lead line of a delivered batch, `Daemon restarted`, `Daemon rejoined`, `Daemon stopped`, `Alert` for a script notice, `Mail: N messages` for a `<mail-pointers>` record and `Agent messages: N` for messages between agents. Command output and the replies to the user's own slash commands stay plain notices. A note card is not a tool call, and a note does not dismiss the startup wordmark.

## Todo card and the stop-time reminder

A `todo` tool result draws as the todo card: a bordered box with the phases and their tasks, folded to a line cap with `ctrl+x` to expand. When a run stops with open todo items (pending or in progress), Frank sends the model a reminder. It sends none when the run ends on anything but a normal stop (an error, an abort, a refusal or a tool-use stop), when the reply ends on a closing question, when an ask is still open, when the run is at its reminder cap, or when children or background jobs are still running. The chat draws that reminder as one warning card titled `! Todo reminder` with the count of open items, its border and mark in the theme colour `todoReminderColour` (mark and title: `todoReminderGlyph`, `todoReminderTitle`); no notice line is drawn above it. The card shows only the open phases and tasks that the reminder text names; completed tasks are left out. The model receives the reminder text unchanged. A reminder from an older session, with no phases in its details, still draws as a plain `[todo-reminder]` notice.

## Tool card titles

A tool card's title says what the call does: an `ask` card shows its first question and how many more it asks, a `hub` card the operation and its target, and for a `send` the first line of the message after them, a `task` card the children it spawns or waits for, or the child and brief section it amends, a `webfetch` card its URL and a `web_search` card its query. A running call, a finished one and a reopened session show the same words. The `lsp` and `memory` cards, and a tool with no title of its own, such as one from an MCP server, show their arguments as `key: value` pairs.

## Tool card bodies

In the redesign a tool card has no box, and its body starts at its header's column, two cells in. The rows of a todo, task, Rules or Decisions card, and a folded failed card's first error row, keep a `│ ` before their text; an expanded body and a diff draw no bar. A copy leaves the two cells and the bar out.

## Pending tool row

When the model starts a tool call, the chat draws its card at once as a pending row, before the arguments finish. The header's note reads `writing… N bytes`, with the byte count growing as the arguments arrive, and the seconds the call has run follow it. A `task` call's note also shows its `name` once the arguments have that value whole. The card takes over at execution, so each call keeps one row. While the arguments stream, the footer's status row reads the tool label rather than thinking. A provider or daemon that does not name the tool at the start draws the card once the arguments show which tool it is.

While a call waits for approval, the status row holds only its spinner and the time, written as the busy row writes it: no phase label and no interrupt hint, since the interrupt key then denies the call (the approval row says so). A quit or copy message takes the row as usual, and the label and hint return once no approval is open.

The approval row sits above the input box while a call waits for a verdict. Its title gives the call's number, the asking job (`this chat`, or `helper <name>` for a call from a helper lane), the tool, and, when other calls wait, `· N more waiting`. Below it the arguments show as rows: `folder: <path>` when the ticket names a folder (a `bash` call's own `cwd` argument is resolved against it and shown as the folder), a `bash` call's command, a `write` call's path and byte count, any other argument as `key: value`, and last the gate's reason without a helper's `helper <name>: ` prefix. Each row is cut in its middle to the pane's width with `…`, so a long command keeps its beginning and end. When a command is cut, the omitted count names the expand key (`ctrl+x`, `app.tools.expand`) as `… N more, ctrl+x`. That key opens the open card to its full height, taking the status, pending and popup rows, and a second press folds it back; the approve and deny keys work either way. The folder and command come first: when there are more rows than `approvalMaxRows` (no such cap while the card is open to its full height with the expand key) and the room left by the window, the first rows stay and `… N more rows` is appended to the hint line (or replaces the body when only one body row fits). The row shrinks before an ask picker so the input box keeps its three-row minimum; an expanded row shrinks a tall draft the same way. The last line is the key hint, `[approve] approve  [deny] deny  [interrupt] deny`, or while the input box holds a draft, `draft: letters type; [interrupt] denies`, where a letter types into the draft and does not answer. A key with no binding is left out of the hint.

In classic, while the status line is shown, a blank row sits above it; the redesign keeps one row.

## Live figures in the busy row

While a turn runs, the busy row above the input draws the turn's output tokens after the interrupt hint: `replying 12s (esc twice to cancel) · ~1,234 tokens · tok/s 42 ▃▅█▆`.

- **Tokens** count every reply of the turn. A `~` marks a figure that is still partly an estimate, four streamed characters to a token. When a call completes, the provider's own count replaces its estimate; a reply that ended with no count keeps the `~`. A reply that arrived whole, with nothing streamed, is added when its call completes. A compaction's summary call is not counted.
- **`tok/s` and the graph** show while a reply streams, from its first full second. The rate is the last sample's. The graph draws the last 16 samples, each at least a second long, and starts again with each reply. Both are estimates from the streamed characters.
- **While a `task` or `hub` call runs beside running children** the row shows `2 lanes running · 45,210 tokens` instead: this chat's running children and their total tokens as the daemon last reported them.
- **The cost**, such as `$0.42`, is what this turn has spent so far: its finished replies, plus what this chat's lanes, nested ones included, have spent since the turn began. A lane that settles during the turn stays counted. Nothing shows until something has a price, so an unpriced model never reads `$0`. A compaction's summary call is not counted.
- **`oldest lane 12m`** is how long the oldest running lane of this chat has run. It shows whenever one runs, also while a reply streams.

The cost and the lane time come last: `2 lanes running · 45,210 tokens · $0.42 · oldest lane 12m`. This chat's lanes are the ones listed under [Messages between agents](#messages-between-agents). Both figures show with `chat.agentMessages` off too, and the lanes' part moves when the daemon next reports.

A row that is too narrow drops whole figures from its end: the oldest lane's time first, then the cost, the graph, the rate and the count. While the row waits on lanes, the token total and then the lane count follow the cost. The figures are redrawn with the spinner. Under `chat.design = redesign` the busy row draws the same figures after the elapsed time, `replying · 12s · ~1,234 tokens · tok/s 42.0 ▃▅█▆ · $0.42`; they leave room for the interrupt cue at the right edge, and the newest-message cue is drawn only where it still fits.

## Hints for unbound keys

These rows never draw a blank where a key should be. In the busy row (`busyHint`), the retry row (`retryStatus`), the ask picker's help lines (`askHelp`, `askEditorHelp`) and the approval row (`approvalHint`, `approvalDraftHint`), a theme text is read as parts, each ending at ` • `, ` · `, `, `, two spaces or a full stop before a space, outside round brackets. A part naming an unbound key loses the innermost round bracket around the placeholder; with no such bracket, or with nothing left of the part, the whole part goes with its separator. A bracket or part that also holds another placeholder, such as a bound key or `{seconds}`, is never dropped: the unbound key is written there as `unbound`. With every key bound, each text is drawn as written. The `/btw` card's `<interrupt key>: cancel` or `close` line is left out while `app.interrupt` is unbound.

While `chat.cancelConfirmMs` is above 0, the busy row and the retry row draw `busyHintTwice` and `retryStatusTwice` instead of `busyHint` and `retryStatus`, and the ask picker draws `askHelpTwice` while a reply is running with no `/btw` question beside it, and `askHelp` otherwise. The pending ask card in the transcript names no cancel key while `chat.cancelConfirmMs` is above 0, because its text is fixed when it is drawn. A theme that changes `busyHint`, `retryStatus` or `askHelp` should set its `Twice` text too.

Under `chat.design = redesign` the busy row's interrupt cue reads `esc twice to interrupt` while `chat.cancelConfirmMs` is above 0, and `esc interrupt` at `0`, while the chat reattaches, or while a side question runs beside the reply.

## Nested calls from an eval cell

A tool that an eval cell calls by name shows its card in the chat while it runs when that tool has a card body or is `task`. The order is the eval card, then the nested call's card as it changes, then the cell's output once the cell completes. Calls of other tools, such as `read` or `grep`, show no card. A nested call's start and end do not count toward the run's tool calls.

## Daemon slow, away or reloading

The start screen keeps its look, and its input line is live from the first picture: keys typed while it is up are kept in the input line, and the start-up work (the panel probe, the profile report, the daemon feed subscribe, the git watch and the update watch) runs after that first frame. When the daemon is slow, the chat keeps retrying the open at start-up and shows `daemon busy, retrying` in the waiting frame. When the daemon goes away, the chat shows one status line, `daemon reconnecting`, or `daemon reconnecting; N lines wait to send` when lines are held, and it reattaches to the same session by itself once a daemon answers. A restarted daemon on a new pid is handled the same way, and the chat prints `daemon pid <old> was replaced by pid <new>; resumed session <id>`. During `frank daemon reload` the chat shows `the daemon is reloading; the line is held and sends when the new image answers` once for that drain, however many lines the drain refuses, and settles the link with the notice `daemon restarted, reattached`. A later drain draws its own line. The screen, the input and any held line survive all three, and held lines go out in the order they were typed. See [daemon.md](daemon.md#a-chat-and-the-daemon-going-away) for the retry and reattach timings.

## The native surface in Tern

`chat.nativeSurface` in [settings.md](settings.md) turns the Tern native surface on. Its built-in default is `false`; with it off the startup probe writes no hello frame and the chat keeps today's TUI. `chat.nativeSurfaceWidth` (default `96ch`) is the most width the transcript cards and the composer take, and it is read only while the surface is on.

At startup the chat writes the TSP hello query, `ESC _ tsp;q;{"q":"hello",...} ESC \`, ahead of the keyboard query, and waits `chat.keyboardQueryTimeoutMs` for the answers. The hello query and the reply check are in `crates/frank-tui/src/tsp.rs`. A terminal that answers the hello gets a Tern surface: the chat writes `o {"id":"s1","mode":"inline","title":"frank","chat":true}` (the `chat:true` flag marks a chat session) and then the style frame from `tsp_parts::style()`, in `crates/frank-chat/src/app/startup.rs` and `crates/frank-tui-chat/src/chat/tsp_parts.rs`. A terminal that does not answer keeps today's TUI.

On each draw that changes the surface tree, the chat sends one `f` frame holding only the ops that change it; a draw with no ops sends nothing. The tree carries the startup wordmark, every loaded transcript entry (not only the rows the view shows, because Tern scrolls `main` itself and never tells the program), each as a card, a tool node or a reply, the approval prompt, and the composer `dock.ed`. In a chat session the user's message is a card with `"chatPart":"prompt"`, each turn is a `col` `main.turn{n}` with `"chatPart":"reply"` (plus `"interrupted":true` when Escape cut the reply short), and the startup block is `"chatPart":"welcome"`. The turn id `n` is the index of the preceding user message in the full transcript whether or not it is in the current window, or of the turn's first grouped child when no user message precedes it, so the id stays stable when that prompt scrolls offscreen. Inside that reply col sit the turn's thinking section, its tool nodes and its assistant markdown children. A standalone entry (a notice, an error, an interrupt, a message or a pointer) closes the open turn, so later tool or reply content takes its own first-child index as `n` (not the preceding user message's), opens a fresh reply col below it and transcript order is preserved. The thinking section is `chatPart:thought` and collapsible; it is collapsed only when not expanded, honoring the thinking expand key (`alt+x` live toggle) and the `chat.expandThinking` startup setting, and it is expanded while streaming or cut, live while it streams. A tool call is a tool card: a tool node, collapsible and collapsed, with `name`, a one-line `target`, the first line of its body as a preview, and a `status` that moves through `pending`, `running`, `done`, `error` or `cancelled`. A notice is a standalone card with `"chatPart":"notice"`; error and other entries stand alone as well.

Each draw diffs the new tree against the last frame by node id. An entry's node is kept from the last draw while its rev in `entry_revs` is unchanged, and the diff skips a node that is the same object as the last one sent. A node that matches keeps its id: its changed props go out as one `set` op. Its text goes out as a `text` append when the text only grew (a streamed token) or a `text` replace otherwise, except a `seg` (a status row's piece), whose changed text goes out in a `set`, since `text` works only on text, md, code, ansi, math, editor, input, shimmer and el. A node only in the new tree is added, and one only in the old tree is deleted. A `set` removes a prop only when it names it as `null`, so a prop the new tree drops is sent that way. The stable numbers in node ids and keys are the entry index less an id base that moves when older messages are put in front, so an older page does not renumber the entries after it.

When the view is scrolled up, the entry at its top is revealed with a `reveal` op (`start`), again when an older page moves the ids so the reader keeps their place; when it returns to the end, the last child of `main` is revealed (`end`). The `focus` op puts the keys on `dock.ask.ed` while an ask's answer editor is open, on none while an ask shows its option list, and on `dock.ed` while the composer holds the keys. A composer in a Vim mode carries that mode as `mode`, which turns Tern's native editing off. When older messages are not loaded, `main` starts with a `button` `main.earlier` labelled `Load earlier messages`; its click sends the `earlier` action, which scrolls to the top and loads the page. The page goes in front and nothing already loaded is dropped.

A frame body over 65 536 bytes is sent in chunks, every part but the last with `c=<id>;m=1;`, back to back in one write, as Tern's transport page requires. Each split falls before a byte that cannot start a parameter, and a blob's `mime=` stays in the first part. The startup block is laid out at the pane's width or `chat.nativeSurfaceWidth`, whichever is less, and its text is set in the mono face with `white-space: pre`; the selector is repeated so it outranks Tern's phone sheet.

Typing in `dock.ed` sends the terminal's `edit` events back to the chat. An `edit` `{"ev":"edit","id","from","to","text","cursor","len"}` replaces the UTF-16 range `from..to` of the draft with `text` and puts the caret at `cursor`; a tap (`from` equal to `to`, empty `text`) only moves the caret and adds no undo step. A `focus` event on `dock.ed`, a tap on the draft, gives the keys back from the side column, as a click outside the column does. Each edit travels in wire order: where its frame stood among the keys, the terminal writes a marker key (F28 to F35, which the chat reads as a marker and never as text). The edit applies when the chat reaches that marker, so the keys before it apply first and the keys after it wait for it. Until its marker comes, an edit waits with the events after it, and no render applies it. An edit applies only when its field holds the `len` Tern measured, and is dropped otherwise. The same splice applies to the ask's answer editor, `dock.ask.ed`, while it is open. A tap on an ask row sends `select` with `item` `dock.ask.N`, which picks that row as Enter does; `activate` is ignored. The terminal submits the draft by sending `e {"ev":"send","id":"dock.ed","text":"..."}`, which submits it as a turn (`TspEvent::Send` in `crates/frank-tui/src/tsp_flow.rs`, handled in `crates/frank-chat/src/app/tsp_events.rs`).

**On a phone.** Pair the phone with Tern's Connect from mobile, turn on `chat.nativeSurface` in [settings.md](settings.md), and open the chat pane. The chat then reads and answers on the phone's Tern surface, with the same transcript the terminal shows. To use the native view for one chat only, leaving the desktop's chats as they are, write a file with `[chat]` and `nativeSurface = true` and start that chat with `frank --config FILE`; the setting in settings.toml turns it on for every chat in Tern.

## Terminal notifications

When a turn that ran at least `chat.noticeMinSecs` (30) ends, or the chat starts to wait for an answer or an approval, and the terminal does not have the focus, the chat writes one OSC 9 notification. It reads `<chat title>: <first words>`, where the words are those of the reply, the error or the question, or `permission <tool>` for an approval. A chat with no name says `frank`. Control characters are removed. Ghostty, iTerm2, WezTerm and kitty show it. `chat.noticeBell` adds the bell.

- A turn you interrupt sends none. When a queued message starts the next turn, the notification waits until the chat is idle, and the longest of those turns counts.
- The focus comes from the terminal's focus events (`?1004`). A terminal that never reported its focus gets nothing, unless `chat.notice` is `always`.
- In tmux the sequence is wrapped for passthrough. tmux needs `set -g focus-events on` to report the focus and `set -g allow-passthrough on` to let the notification out, or `all` to let it out of a window that is not on screen.
- `chat.notice = "off"` sends none, and `frank -p` never does. The settings are in [settings.md](settings.md).

The focus state and the encoding are in `crates/frank-tui/src/osc.rs`; the chat's side is `crates/frank-chat/src/app/notice.rs`.

## Terminal output

Every terminal write goes through one output sink, `TtyOut` in `crates/frank-tui/src/sink.rs`: a `write` appends to a buffer, and a `flush` hands the whole buffer to one writer thread as a single chunk, so an escape sequence is never split mid-sequence. The ratatui backend draws through `terminal::Tui` (`Terminal<CrosstermBackend<TtyOut>>`), and the startup pad, OSC queries and program status, kitty image transmits, mouse capture and Tern surface frames use the same sink. A `flush` waits while more than 4 KiB is unwritten and the terminal is still reading, so a slow terminal holds the chat as a blocking write would, and key echo stays close behind. The writer records progress every 512 bytes, and once nothing has been written for 1 second the terminal counts as stopped and a `flush` no longer waits, so a terminal that stopped reading never holds the chat and ctrl-c still exits. A chunk that would take the bytes already waiting past 4 MiB is dropped, and once the terminal has read the queue the chat gets a SIGWINCH and repaints the whole screen. Kitty image transmits are sent once per process, which a repaint cannot restore, so they are queued past that cap (`sink::write_once`) and never dropped at it. Restoring or leaving the terminal (quit, suspend before a child editor, panic) first gives the queue 1 second from the start of the quit to be written, however fast it is being read. A terminal that keeps up loses nothing. On a slow or stopped one the screen frames still unwritten after that second are dropped, including ones a main-screen chat would have left in scrollback; the chunk being written is finished, and `write_once` bytes, stderr lines and the restore sequence (also sent with `write_once`) stay queued. A write error drops the queued frames and fails the sink so a hung-up terminal never hangs the process. The exit hints, the side-panel warning and the `FRANK_DRAW_IO` line (`draw_path_io=<n> frames=<n> unchanged=<n>`, where `unchanged` counts the frames whose drawn buffer equals the previous drawn frame) are stderr chunks in the same queue (`sink::write_stderr`), in order with the frames and never dropped at the cap. The chat waits for the exit hints until the drain timeout (1 second) passes with nothing written, so a slow terminal gets them and a stalled one loses them. `sink::drain(timeout)` waits until the queue is written, giving up only after `timeout` without progress, so it does not wait again for a terminal already stopped that long: it runs after frames are dropped, after the restore sequence is queued, and after an OSC query is queued, so a query is on the wire before its reply is awaited.
