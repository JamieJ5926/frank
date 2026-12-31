# Compaction and the root context packet

Compaction shortens a chat's transcript when it nears the context limit. A root chat also reloads a
short state packet, the root context, into its system prompt. This page covers both.

## What compaction keeps and drops

- A compaction summarises the messages before a cut point and appends a compaction entry to the
  session file. The summary is `extractive` by default (`compaction.summary`): it lists each turn's
  opening text with no model call, and `llm` asks the model to write it. The entry names the first
  kept entry, so the summarised messages stay in the file and leave the live transcript
  (`crates/frank-runtime/src/runtime/summary.rs`, the compaction path that calls
  `append_compaction`).
- A `/compact` or `/handoff` that runs outside a turn can be stopped before it saves: Esc in the
  daemon chat, or a `Cancel` for the session from another client, ends it. The chat keeps drawing
  and reading keys while `/handoff` runs, as it does during `/compact`. The history and the handoff
  note stay as they were: no compaction or handoff entry is appended and no note file is written. A
  summary request already sent may still be recorded in the session file as a call record
  (`record_summary_calls`, `crates/frank-runtime/src/runtime/summary.rs`). The daemon stores the
  command's cancel token on the session entry for as long as it runs (`hold_cancel` and
  `release_cancel` in `crates/frank-daemon/src/registry/entry.rs`, set in
  `crates/frank-daemon/src/server.rs#rpc`), so a cancel reaches it through the same token a turn's
  cancel uses. The chat sends its own cancel on a second connection, because the daemon serves
  a cancel of this session on the chat's own connection only after the compaction. While a
  compaction or any other idle command holds that connection, a session listing on it is refused at
  once as busy (a local chat lists from its own files, states unknown; a peer chat shows
  `chats could not be listed`), a cancel of another session runs, and every other request runs
  afterwards in order. That connection goes to the daemon the chat runs
  on: the local socket, or, for a chat attached to a peer machine, the peer's TCP address with the
  peer's token (`cancel_beside`, `crates/frank-chat-remote/src/remote/commands.rs`). A cancel that
  arrives after the summary is saved changes nothing: the command still succeeds.
- A `/compact` that makes no summary says why: the session was just compacted, there are too few
  messages to summarise, or every message not yet summarised is in the recent part a compaction
  keeps (`compaction.keepRecentTokens`). The reason is typed (`NothingToCompact`,
  `crates/frank-rpc/src/port.rs`) and reaches a daemon client as the error text of the reply
  (`refusal`, `crates/frank-runtime/src/runtime/summary.rs`). A threshold compaction with nothing
  to summarise shows nothing.
- The live transcript is then rebuilt from the session branch with `build_session_context`
  (`crates/frank-runtime/src/runtime/summary.rs#run_compaction`). Messages from the cut point on are kept; the summary stands in for the rest.
- The summary carries a `carried-context` block that the harness writes, not the model: every tool call rendered as `name(arguments)` (file contents cut, see below), and every user message of the summarized span and a split turn's prefix, verbatim, deduplicated and oldest first. The block rides in the summary request as well, so a span larger than the request's byte budget still hands the model the tool calls its newest messages name, and a later compaction reads the block back out of the previous summary and writes it again instead of trusting a rewrite (`crates/frank-session/src/session/compaction/carried.rs`, `carry_context`). A handoff note carries the same block, since it stands in for the whole transcript.
- The summary ends with `<read-files>` and `<modified-files>` blocks: the 40 most recently used paths of each, newest first. A line counts the paths left out. A path is listed only when it names a file: `agent://`, `artifact://`, other `://` addresses and `/tmp` scratch files are left out. Paths carried from an earlier summary count as older than the summarised span's paths (`crates/frank-session/src/session/compaction.rs`, `file_lists`).
- The summary transcript cuts each tool result at `[compaction] toolResultMaxChars`. Of a tool call it cuts only file
  content, at `[compaction] toolArgsMaxChars`: in a `write` or `edit` call, the string arguments named `content`,
  `oldText`, `newText`, `patch` or `anchor`, at any depth, so each item of `edits`. A call whose `path` holds `://`
  stays whole, so a message to a child (`agent://`), a device's arguments (`fr://`) and a service's input (`proc://`)
  keep every character; `conflict://` is the exception, since its content goes into a file. Calls of other tools,
  commands, task briefs, paths and other arguments stay whole. Both keys are in `assets/config/app.toml`; to change
  them, point `FRANK_APP_CONFIG` at an edited copy of that whole file. Branch summaries and memory extraction read the
  same cut text. The reviewer transcript keeps full arguments.
- A harness notice (a custom message) is labelled `[Harness notice]` in the transcript an `llm` summary reads, never `[User]`. An `extractive` summary writes it as a `notice:` line in the tool results' share of its budget.
- The `llm` summary prompts (`assets/prompts/compaction/summarize.md`, `update.md`, `turn_prefix.md`) ask who made each decision, the user or the assistant. They quote an unresolved error exactly and keep a question still waiting for the user's answer in its exact wording. An In Progress or Blocked item leaves the list only when the messages show it finished, cancelled or replaced, and the summary records which. A split turn's prefix summary has Decisions and Running and Unresolved sections.
- The `carried-context` block opens with the session's opening message in a section of its own, written first. It is verbatim, clipped to its allowance and never dropped. It is known only from the previous block's own opening section, or, when there is no previous summary at all, from the span's first user message. Any other previous summary leaves it unknown, and no opening section is written: a chat whose first compaction was written by a build that keeps the opening is known from then on, and one whose first compaction was not stays unknown, so no later ask is passed off as the opening.
- The `carried-context` block renders each call with the same file-content cut, and keeps user asks whole, bounded by the block's budget. Only a user message can be an ask. A harness notice (a custom message: reminders, job notices, mail pointers, failure notes) is never carried as an ask; its type decides it, not its text. A whole context-meter line (`Context: N of M tokens used (P%).`, with the new_context hint the loop adds at 70% or more) that an older block stored as an ask is dropped when the block is read back; a user's message that merely contains one is kept.
- The block is bounded by the summary's own chars budget (`compaction.reserveTokens` × `compaction.summaryBudgetPermille` × the app document's `compaction.charsPerToken`), and by a quarter of the room the summary request has left in the model's window, so the block cannot by itself push that request past a small model's window. The opening message has an allowance of its own, another quarter of that room, so the block as a whole stays within half of it. The asks take up to three quarters of the block's budget and the tool calls the rest. The previous block's items come first, the span's follow, and a split turn's prefix comes last: items over the budget drop from the oldest end and each section's marker adds the drops earlier compactions recorded, so it states how many items the section has dropped across all compactions and nothing leaves silently, and the newest item is kept clipped rather than dropped, so the newest state always survives.
- An item is stored as one line, with a newline, a carriage return and the escape character itself escaped, so a command or an ask that spans lines reads back exactly and can neither end the block nor start a second item. A user message is not an ask when every non-whitespace character of it sits inside a tag block (`<system-notice>`, `<mail-pointers>`, `<session-history>`); a message that carries such a block and the user's own words below it is an ask, whole.
- After the summary the model reads a short notice that the summary is unverified notes and may be
  wrong or incomplete. When this session can call `history_search` with `all_roles: true` (offered
  directly or mounted as a device), a second sentence tells it to find the original message with that
  call before relying on an exact error, path or number. A seat without the tool, plan mode that drops
  it, or `sessionSearch.enabled = false` gets only the first sentence. `all_roles: true` is needed
  because `history_search` without it returns user messages only, never a tool result. The words live in
  `assets/prompts/compaction/notice.md` (`crates/frank-session/src/session/compaction_notice.rs`).
  They are chosen when the compaction lands and stored in the compaction entry's `notice` field, not
  in its `summary`. So the text is the same on every later turn, the next compaction does not stack
  it, and a session compacted before the field existed loads as before. A tool change after the
  compaction does not rewrite the notice; the next compaction writes a new one. A handoff note
  carries no such warning.
- When the todo list still has pending or in-progress items, a second note follows in the same
  `notice` field and names them under their phases, so the model continues them or marks them done.
  It follows a summary and a handoff note alike. Its words are `assets/texts/todo_compaction_note.md`.
  A model that cannot call `todo`, a print run and `todo.reminders = false` get none.
- The running-work note, `assets/texts/running_compaction_note.md`, lists the agents and background commands the chat still has running when a compaction lands, and when a handoff lands. The harness writes it from the chat's own registry of children and jobs, so it does not depend on `todo.reminders` or on the model calling `todo`. Each child is one line, `- agent <lane or id> <label> (<seat>)`. Each background job or service is one line, `- command` and its line (id, state, seconds, command), cut to `compaction.toolArgsExcerptChars`. The note's count is the number of lines. Nothing is written when nothing runs. It is stored with the notice, so later turns read the list as it was when the compaction landed.
- The system prompt is rebuilt afterwards by `refresh_prompt` (`summary.rs#refresh_prompt`). The rebuild re-reads
  the instruction files, rules and memory. It keeps the handoff note the chat started with
  (`crates/frank-runtime/src/runtime/chat.rs`, `keep_handoff` in the surface build) and re-reads the
  root context packet, so a compaction always leaves the chat with the current packet.
- A handoff compaction writes a note file to `handoff.dir` and commits it in place of the transcript
  (`summary.rs`, `handoff`). The note is still loaded at the next session start.
- A `new_context` call can name a `focus`, the text its summary must keep. The runtime passes it to the same
  compaction as `/compact <focus>` (`chat.rs`, `apply_context_request`; `compaction.rs`, `compact`), so it
  heads an extractive summary, or goes into the `llm` summary prompt, as the "Additional focus" line. A call
  without a focus summarises as before.
- Tool-result pruning shortens old tool results in the live transcript. The rules are set by `compaction.pruneToolResults` (default off), `compaction.pruneBeforeTurns` (default 10) and `compaction.pruneKeepChars` (default 2000). The last `pruneBeforeTurns` assistant replies stay untouched, and only tool results are changed. An older result longer than `pruneKeepChars` characters keeps its first `pruneKeepChars` characters, then one notice line naming the tool and the characters removed; its images are dropped. The session file on disk keeps the full text of every result. A prune also appends a `tool_result_prune` entry ([sessions.md](sessions.md#tool-result-prune-entries)), so a context rebuilt from the file equals the pruned one. Before an automatic compaction, the prune stands in for it only when the context is then under the threshold and the prune freed at least `compaction.pruneMinPercent` (default 10) of the prompt; otherwise nothing is pruned there and the compaction runs. The pass is `prune_tool_results` (`crates/frank-session/src/session/prune.rs`), called from the live-context rebuild at the end of `run_compaction` (`summary.rs`). A tree move and a handoff do not prune. Recovery reads are never pruned: a `read` whose `path` has an entry, split on `;` and whitespace, that starts with `skill://` or `artifact://` (any selector), or whose file name (the text after the last `/` and before the first `:`) is a `frank-result-<hex>` handle (`frank_tool_api::spill::is_result_handle`, covering a bare handle, a `page` argument or `:selector`, and the spill file's absolute path). Ordinary file reads and shell output stay pruned. Pruning also changes the prefix a finished reply's `replayKey` was stamped from, so in the live context the thinking of finished replies after a pruned result is not replayed, in the live context and in a resumed session alike ([lanes.md](lanes.md#what-a-revive-replays)). Context overflow recovery still frees room, because it summarises everything before the kept tail (`compaction.keepRecentTokens`), exempt or not.

## Where the packet loads

- **Startup.** `crates/frank-runtime/src/runtime/prompt_build.rs` (`build_prompt`) adds a `root_context`
  block next to the `handoff_note` block, for root sessions only. Lanes get no packet.
- **After compaction.** The packet is read again by the prompt rebuild that follows every compaction
  (`crates/frank-runtime/src/runtime/summary.rs#refresh_prompt`).
- **Every 20 turns.** `ROOT_CONTEXT_EVERY_TURNS` (`crates/frank-runtime/src/runtime/chat.rs`, value 20)
  sets the interval. At the start of every 20th root turn, `run_turn` rebuilds the prompt, which re-reads
  the packet. The constant is not a settings key: no install sets it.

A missing packet file is a no-op: the prompt is built without the block.

## Compaction model

`compaction.summaryModel` names the model an `llm` summary runs on, as a catalog row or a `@alias`. When it is empty, the session's model writes the summary. A configured model that fails is replaced by the chat's own model, as below. A non-empty `compaction.summaryModel` with `compaction.summary` not `llm` is refused with an error naming the setting and the selector. Branch summaries and handoffs keep the session's model.

A lane's `llm` summary runs on `compaction.laneSummaryModel` when it is set, and on the lane's own model when it is empty. When the selector names the model the lane's chat already runs on, the summary keeps that model and the chat's current account on its own route with no fallback chain, so it can share the chat's prompt cache without moving the summary to another model; an explicit account pin is kept too. A selector set beside a summary that is not `llm` is refused with an error naming the setting and the selector. A lane's handoff keeps the lane's own model too, so `new_context` never sends a lane's summary to another model. `compaction.summaryModel` remains root-chat-only, and a root chat is a session with no lane seat.

`compaction.summaryThinking` sets the thinking level the `llm` summary runs at. When it is empty, the summary runs at the session's own level. Branch summaries and handoffs keep the session's level. A lane summarises at `compaction.summaryThinking` when it is set, never above the lane's own thinking level; when it is empty, the lane summarises at its own level. Memory extraction does not follow the session's level: it runs at `memory.extractThinking`, which defaults to `off`.

### When the configured model fails

When the model named by `compaction.summaryModel` or `compaction.laneSummaryModel` has failed for good, the same summary is asked for once on the chat's own model (the lane's own model for a lane), on the chat's current account, by the in-chat request when the conditions below hold. "For good" is after the moves a summary already makes: the model's other accounts, the retry after a length stop with thinking off, and an automatic compaction's rate-limit waits. It covers a selector that cannot route, any error the provider answers (such as 402, 429 or 5xx), an empty or cut reply, and a prompt too long for the window. A summary call has no retry for a 5xx, so that switches at once. A cancel and a spent daily cap start no second attempt.

The switch writes one log line, `frank: compaction summary falls back to the chat's own model <model>: <why>`. The compaction entry's `details.model` names the model that wrote the summary, and is absent from an extractive one. Each attempt is recorded in metrics under its own model. The switch follows no fallback chain and leaves the chat's route where it was. If the chat's own model fails too, the compaction fails with its error; an automatic one still writes the extractive summary when either model was refused for quota or a rate limit.

### How the summary is asked for

An `llm` compaction summary is asked for in one of two ways. The reply is read and stored the same way after both.

- **Serialized.** The messages to summarise are written out as text and sent in a request of their own, with the summariser's system prompt (`assets/prompts/compaction/system.md`), no tools and no cache markers. It shares nothing with the chat's requests, so every token is paid for at the input price.
- **In the chat.** The chat's own next request (its system prompt, tools, history, cache markers, thinking and conversation key) is sent with one more user message at the end, That added message holds the rules of `assets/prompts/compaction/system.md`, names the first kept message by its opening words (at most `compaction.userExcerptChars` characters), and then holds the bounds, the same summary or update prompt, and focus. The history is read from the prompt cache the chat's last turn wrote.

The chat's own request is used only when all of these hold; otherwise the summary is serialized:

- The summary runs on the provider, model, api and account the chat's turns use, including when `compaction.summaryModel` or `compaction.laneSummaryModel` names that same model. A different summary model shares no cache with the chat, so either selector naming another model always sends the serialized prompt.
- A turn was sent with the present system prompt, tool list and history, and the newest reply is younger than the cache lives: one hour with the one-hour marker, else five minutes. `cacheRetention = "none"` keeps no cache. For a relayed model, or a provider that also has a key of its own, five minutes is assumed unless `cacheRetention` says `long`.
- The summary thinks as the turn did: the same level (a lane's lower `compaction.summaryThinking` leaves the in-chat path and uses the serialized prompt), and on an `anthropic-messages` row without `adaptiveThinking` a reply cap that leaves the thinking budget as it is. The cap does when it is the row's own `maxTokens`, or when it holds the largest `thinkingBudgets` value plus the row's `minOutputTokens`.
- Fast mode is off.
- The context, the added message, the reply's cap (`compaction.summaryTokens`, or the row's `maxTokens` when it is `0`) and `contextReserveTokens` fit the model's window together. A row with a large `maxTokens` and a trigger near the window's end does not leave that room; a lower `compaction.summaryTokens` or an earlier trigger does.
- It costs less at the row's own prices, price tiers included: the context the last request sent at the `cacheRead` price, plus the last reply, the messages after it (such as fresh tool results) and the added message at the `input` price, because the cache does not hold those yet, against the serialized prompt at the `input` price. A split turn sends two requests, so the context is counted twice. A row with no `cacheRead` price is serialized.
- The history does not end in a tool call without its result, and the messages that bound the summarised part have text to quote.
- The request still holds all that the serialized prompt would read of the messages to summarise. That prompt reads them from the session, so when a prune, a cut after a context overflow or an extension's request hook shortened one of them in the request, or a changed brief reads differently there, the summary is serialized.

When the reply to the chat's own request is a tool call, stops at the output limit or is not in the asked format (no `## ` heading), or the request overflows the context, the summary is sent once more, serialized. After a stop at the output limit with thinking on, it is sent with thinking off when the row can turn thinking off; otherwise it keeps the level. Every request is recorded and counted. A split turn's second request is then serialized too. Other errors end the summary as they do on a serialized one. Handoffs, branch summaries and memory extraction are always serialized. The code is `InChat` in `crates/frank-session/src/session/compaction.rs`, `cached_chat_request` in `crates/frank-runtime/src/runtime/summary.rs` and `Agent::next_request_context` in `crates/frank-agent/src/agent.rs`.

### Limits and the trigger

A summary call that stops at the output limit while thinking was on is sent once more with thinking off; this covers every summary call, including handoffs, branch summaries and memory extraction. Both calls are recorded and counted. A second length stop, or one with no thinking, fails that compaction, handoff, branch summary or extraction. A row that cannot turn thinking off (its `thinkingLevelMap` has no `off`) is not retried. A request asked in the chat is the exception: after any length stop it is resent serialized, and these rules then apply to the serialized request. A row with `adaptiveThinking` cannot disable thinking on the wire, so `off` sends the row's `off` effort (`low` by default). A cancel between the two calls stops it before the retry is sent. The extractive fallback applies as before: only to an automatic compaction whose summary call was refused for quota or a rate limit.

A compaction summary call that is refused for a limit follows the rule of a turn's call ([configuration.md](configuration.md), `retry.maxAgentDelayMs`). Another account or chain step is tried first. When none is left and the named wait is longer than `retry.maxAgentDelayMs`, the call ends at once, and the error names the provider and when its limit ends. A configured summary model hands over to the chat's own model first (above). An automatic compaction then writes the extractive summary with a warning that carries that error, and the run goes on. A compaction that was asked for (`/compact`, the `compact` tool) reports the error and leaves the context as it was. An automatic compaction waits out a shorter rate limit under `retry.*`, and an interrupt ends the wait at once.

The trigger is the context window minus `compaction.reserveTokens`, where the reserve is at most half the window. `compaction.thresholdPercent` lowers the trigger, but never below `compaction.keepRecentTokens` plus twice the reserve, and the token caps lower it too. The kept tail is `compaction.keepRecentTokens`, or half the trigger when that is smaller, so the tail stays under the trigger. The summary budgets are sized from the reserve, or from half the room between the kept tail and the trigger when that is smaller.

A tool result that would cross the threshold, or does not fit what is left of the context window, is replaced by a notice only when the notice is smaller than the result. A result no larger than the notice is returned unchanged.

During a run, the threshold check and a `compact` tool request are tested at the end of each tool batch that the run goes on from, before any queued steering messages are taken. The compaction entry therefore follows the tool results directly, and messages queued meanwhile, such as job notices and steers, reach the model after it, on the next request.

## Context figure for the model

The model is told how full its context is with a tail reminder, `Context: <used> of <window> tokens used (<percent>%).`, so it can judge when to compact. The reminder is for the model only: it is not drawn in the chat and `attach` prints nothing for it, while the session file keeps it (an HTML export marks it hidden). The used count is the one the trigger reads (`estimate_context_tokens` over the transcript, anchored on the newest reply's usage), and the window is the row's. The reminder rides a request on the run's first request, and again each time the use moves to another tenth of the window. Once the use is at or over 70% and `new_context` is offered, the reminder also names `new_context`. Nothing is sent when the row declares no window, or on a request that goes on from a paused reply, which must end with that reply. It sits at the tail of the messages, after the other reminders, and never in the system prompt, so an earlier message is not rewritten. It is not a setting.

## Asking for a compaction

An agent can ask for its own compaction with the `compact` tool, and can name a `focus`, the text the summary
must keep. The focus is handled as in `/compact <focus>`: it heads an `extractive` summary and steers an `llm`
one. An `llm` summary carries the focus in both its history request and its split-turn request. The compaction runs before the model's next request and the turn then goes on. It works in a lane as in a
root chat (`crates/frank-runtime/src/runtime/chat.rs`, `apply_context_request` and `apply_compact`).
`docs/tools.md` has the tool's full behaviour.

A seat with a tool list has the tool only when that list, in its `agent.md`, names `compact`. To see which seats name it, run `git grep -n 'compact' -- 'assets/roles/*/agent.md'` from the repo root. The list changes with the roles, so this page does not keep one. The root chat and a seat with no tool list run on `defaultTools`, which leaves `compact` out:
they get it when the `defaultTools` setting names it, or a `--tools` list that names it.

`researcher` and `reviewer` leave it out because few of their lanes grow long. Each tool adds to every request: the `compact` definition is about 580
characters, roughly 150 tokens, besides its one-line entry in the system prompt.

Idle compaction (below) leaves lanes out: a lane is never compacted merely for sitting idle.

## Lane threshold

`compaction.laneThresholdTokens` (default `-1`, off) is the token line a lane compacts at. A seat's `compactionThresholdTokens` frontmatter key in its `agent.md` gives that seat's lanes their own line. A seat that extends another takes that seat's value unless its own `agent.md` names one, so a line set once on a base seat reaches the seats built on it, and a seat that names its own keeps it. A seat's `compactionThresholdTokens`, when set, replaces `compaction.laneThresholdTokens` for that seat; the model catalog row's `compaction_threshold_tokens` and the context window minus `compaction.reserveTokens` still cap it, and `compaction.thresholdTokens` still caps every session. A seat with no value keeps the lane-wide line. None of these moves the root chat's line, which keeps `compaction.thresholdTokens` and the other root settings.

`compaction.thresholdTokens` stays the absolute cap for every session, a lane included, so a root chat's line below a lane's own line still fires first. Setting the lane line is how a lane is made to compact earlier than the root, not later.

A threshold compaction needs the model row's `contextWindow`: a session whose row names none is not compacted at any of these lines, and the length-stop check cannot cut it either. A provider overflow error can still force a compaction, and a manual `/compact` still takes the keep-budget cut.

## Idle compaction

`compaction.idleSecs` compacts a loaded chat that has sat idle for that many seconds, with nobody waiting on it. It is off at `0`, the default. `300` is the suggested value. The chat must be at or over `compaction.idleThresholdTokens` (default `200000`) of context, have no turn running or queued and no wake owed, and not be a lane's. An attached client does not stop it, since an open, unattended chat is the main case. The compaction is the manual `/compact` path with no focus text.

A chat compacts once per new entry, and a failed attempt is not repeated until a new entry comes. That mark is held in the daemon's memory, not in the session file, so after the session is reloaded (an eviction, or a daemon restart) the chat is tried once more. A message or command that arrives during an idle compaction cancels it and is answered after the chat is back; a steer sent meanwhile is held for the next turn. Keep `compaction.idleSecs` below `daemon.sessionIdleEvictSecs`: an evicted chat is not loaded, so it is not compacted.

Steers held during an idle compaction are sent as the next turn when it ends. When a message or command cancelled the compaction, a plain message carries them ahead of its own text in one turn, and after a command they are sent once it has run. A command line, such as `/name`, is not given them: they stay held.
