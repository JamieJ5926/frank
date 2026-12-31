# Deferred tools and `load_tools`

Every tool a request offers costs its schema on each request. `tools.lazy` names the tools whose
schema a run does not send. The prompt's tools block names such a tool: by name alone in the default
`compact` style, as `- <name> (device): <summary>` in `full` (`prompt.toolsInventory`,
[configuration.md](configuration.md#the-system-prompts-tools-block-prompttoolsinventory)).

The `names` module of `frank-tool-api` holds a constant only for a tool name that Rust code refers to
by it. Every other tool declares its own name in its own crate.

## What Frank starts with

A new install starts with 13 tools on, the `defaultTools` list: `read`, `grep`, `find`, `ls`, `edit`,
`write`, `bash`, `todo`, `task`, `wait`, `jobs`, `ask` and `webfetch`. No other built-in tool is offered. Extension tools
follow `defaultExtensionTools`, which is `["*"]` (every extension tool the registry offers).

`eval` is the fourteenth tool, and it is off until `eval` is added to `defaultExtensionTools`. That
setting is `["*"]` today, which does not name `eval`.

Any other tool is switched on by naming it in `defaultTools`. The setting replaces the whole list, so
name the 13 above as well. From the shell:

    frank config set 'defaultTools=["read","grep","find","ls","edit","write","bash","todo","task","wait","jobs","ask","webfetch","web_search"]'

Or the same line in `settings.toml` in the agent directory:

    defaultTools = ["read", "grep", "find", "ls", "edit", "write", "bash", "todo", "task", "wait", "jobs", "ask", "webfetch", "web_search"]

## The intent field

Every offered tool schema carries a required `intent` property, `{"type":"string"}` with no
description, so each call the model makes says why it runs. `offered_definitions` in
`crates/frank-agent/src/offered_definitions.rs` adds it to the tool list a request offers, so every
provider, the stored tool list and the prompt fingerprint carry the same schema. A tool whose own
schema already declares an `intent` property keeps its own. The added property is wire-only: the
loop's validator compiles the tool's own `parameters` and never sees the added field, and the loop
removes `intent` from the arguments (`strip_intent`, same file) before `prepare_arguments` and
validation, so the tool never receives it while the transcript's tool call still records it. The
repeat-call reminder (`loop.repeatToolCallThresholds`) also compares a call with the injected
`intent` left out, so a repeated call worded with a new intent still counts as repeated. The
offered definition can differ from the held one: `yield` offers `report` as required on a seat with
no `output` schema, beside `intent`, while its held `parameters` keep `report` optional so an empty
call still reaches the empty-result retry (`offered_definition`, `yield_tool.rs`).

For one call repeated back to back with the same result, the model gets a gentle note at the first
count in `loop.repeatToolCallThresholds`, and at each later count a reminder that names the tool,
the count and the arguments. A call whose result changed starts the count again, so polling a job
that is progressing gets no reminder. The spill handle of cut output (the random name after
`artifact://`) is not compared. A call with no result is compared by name and arguments. For a
cycle of 2 to `tools.repeatCycleLongest` calls (default 4), gone round with the same arguments and
the same results, it gets a reminder that names the calls and the full rounds when the rounds reach
one of those counts. A call whose result changed breaks the cycle, so polling with new output never
counts as one. Nothing is blocked. 0 or 1 turns cycles off.

## What the model can do with a deferred tool

- Call it by name, as usual. A direct call runs the tool, but the arguments are not known to the
  model until its schema is loaded.
- `read fr://<name>` returns its docs and its argument schema.
- `write` a `fr://<name>` path, with the arguments as a JSON object in `content`, runs it. The tool
  gets the same cancel and steering signals as on a direct call, so `eval` detaches a running cell
  and `hub` `op: wait` ends early when a message arrives. One difference: under
  `chat.interruptMode=wait` a plain steer does not end a `hub` wait run this way, because the call
  the loop sees is `write`; only a forced steer does. A `bash` interceptor refusal still counts as
  a call that ran, so it does not end the wait.
- `load_tools` with `names` set to the tool names adds their schemas to the offered list. The
  schemas are offered from the next request on. A compaction, a model switch or a reload rebuilds
  the prompt and carries the loaded names to the rebuilt devices; a name the rebuild no longer
  mounts is dropped. `load_tools` asks no approval: it changes only what is offered. In a lane it
  adds no schema and answers with the tools' docs instead ([Lanes](#lanes)).

`read` and `write` are never deferred: they carry the device transport. A tool the run's gate
denies is never a device, so `load_tools` cannot offer it.

## Lanes

A lane defers `tools.laneLazy` on top of `tools.lazy`. The root chat, one-shot runs and
`frank prompt dump` ignore `tools.laneLazy`; `frank prompt --agent <seat>` applies it for every seat
but `root`, listing the tools a new lane of that seat gets, its extension tools included and MCP
tools left out (a dump starts no server). `frank seats`
marks a tool `(device)` by the same rule: a new lane's deferred names on every seat row but `root`,
whose row follows `tools.lazy` alone. An entry is a tool name, or an MCP prefix that starts
with `mcp__` and ends with `__`: `mcp__` defers every MCP tool, and `mcp__<server>__` defers one
server's MCP tools. The prefixes apply in lanes only.

A running chat keeps its sent system prompt and tool list while its context key is unchanged. A changed instruction
block is delivered once as a trailing update; a changed tool list rebuilds the prompt and tools at the next settle. A
new lane has no `load_tools`, and reaches a deferred tool with `read fr://<name>`, then `write` to
`fr://<name>`, or a direct call. A lane resumed from a session whose stored tools list already
sent a schema keeps sending it. If that list carried `load_tools`, it stays and answers with the
tool's docs instead of adding a schema. A run without `write` sends every schema.

## Settings

`tools.lazy` defaults to the list in `crates/frank-settings/src/tools.rs`: the pack tools (lsp, memory,
board, web and similar). `webfetch` and `eval` are not in it. `webfetch` is in `defaultTools`, so its
schema is sent with each request. `grep`, `find` and `ls` are not in the default either. A run that
wants them deferred sets this line in its settings file:

    lazy = ["ast_grep", "history_search", "hub", "lsp", "web_search", "memory", "board_update", "board_add", "board_claim", "board_list", "github", "webfetch", "eval", "browser_read", "grep", "find", "ls"]

With that line the t0 bench's first request is 4974 tokens against 5652 on the default list in force at
head 5c002fbe8 (see the bench note in the lane report). A deferred `grep`, `find` or `ls` costs a
`load_tools` round trip for a weaker model, so those three stay out of the deferred default.

`load_tools` is mounted only when the run has `write` and at least one device, so a run that defers
nothing lists no `load_tools` tool. A new lane never lists `load_tools`; a lane resumed from a
session whose stored list carried it keeps it and answers with the docs.

## Cost

A loaded schema changes the offered list, which sits before the messages in the cached prompt
prefix, so the first request after a load pays a cache write for the whole prefix. A run that
never loads a tool keeps the prefix it started with. The session's stored tool list leaves loaded
schemas out, so a resumed session offers only what its own run loads. A lane never loads a schema,
and a resumed lane keeps the list it already sent.

## Limits

- Devices from an extension or MCP tool named in `tools.lazy` are mounted by the prompt build, not
  by the built-in tool table. Outside a lane `load_tools` is mounted only when a built-in tool is
  a device; a run whose only devices come from extensions reaches them through `read fr://` and
  `write`, and a direct call runs them. A new lane mounts no `load_tools`.

## `load_tools`

Brings the schemas of deferred tools (named in the prompt's tool list) into the offered list, for the requests
after the call. Input: `names`, an array of tool names (required). A name that is not deferred is
reported as unknown, and the reply lists the deferred names. Use it before calling a deferred tool
whose arguments you need to know; a direct call to a deferred tool still runs. The schema is offered
from the next request on, so a call in the same turn does not see it. In a lane it answers with the
tool's docs and schema instead, and the offered list stays the same; a new lane has no `load_tools`.
Settings: `tools.lazy`, `tools.laneLazy`.

# Output truncation

## The per-result byte cap

A tool result is capped at `toolResultContextPermille` thousandths of the model's context window,
in bytes at `compaction.charsPerToken`, never above `[tools] maxBytes` in
`assets/config/app.toml`. A result over the cap is truncated, and when `spillResults` is on its
full text spills to a `frank-result-<hex>` artifact that the notice names. The cap is
`ToolLimits::byte_cap` and `ToolLimits::for_window` in `crates/frank-fmt/src/truncate.rs`; the
truncation notice is in `crates/frank-tool-api/src/output.rs`.

## The context guard

A finished call's result is returned unchanged if it fits what is left of the model's context window,
which the calls of one batch share. That holds also for a result that pushes the context past the
compaction threshold: compaction runs before the next request, as it does for a context already past
the threshold. The token estimate is `estimate_context_tokens`, in
`crates/frank-session/src/session/compaction.rs`. The threshold check before a request waits while a
message is queued, so the request that carries the message is sent first; a provider that then reports
a context overflow is answered, while automatic compaction is on, by the overflow compaction and retry.

A result that does not fit is dropped: a CONTEXT LIMIT message says that the call finished, gives the
exit status where there is one, says that the output was dropped and warns against repeating a call
with side effects. A result no longer than the message is returned unchanged.

# `eval`

Runs one cell in a persistent kernel for one language. Input: `language` (required; `py` for Python,
`js` for JavaScript, limited to the kernels that connected), `code` (required; one cell), `timeout`
(seconds; `0` or omitted uses the kernel default), `reset` (before the cell, starts a new kernel
process for this language, so the old process and its memory are released). State persists per
language across calls until a reset. A lazy language's kernel starts on its first cell. A steering
message while a cell runs returns a placeholder naming the call under
the default `chat.interruptMode=immediate` (or a forced steer): the cell keeps running to its end
in the kernel and its output arrives once with the next `eval` call for that language, so do not
re-run it. In `wait` mode a plain steer does not detach a running cell; only a forced steer does. A call
with `reset: true` stops the detached cells of that language instead of waiting for them. That call
delivers what a stopped cell had printed, under a line naming it as an earlier cell this reset stopped,
which does not make the call an error; a detached cell that still waited for the kernel is reported as
dropped before it ran. Use `eval` for loops, counts and one-off data work instead of writing a new script;
keep a script file only when it is rerun or scheduled.

A kernel does not inherit the environment names `bash.withholdEnv` matches (default `*_API_KEY`);
variables the kernel's own launch adds stay, and `[]` keeps every name. A kernel that is already
running is not restarted when the setting changes. MCP servers and extensions are not affected: they
inherit the full environment.

The `eval` grant comes from a seat's `extensionTools` front matter. The general and track-level
orchestrator seats and the coding workflow and implementation seats carry it; the read-only
`explorer` and `researcher` seats do not. A child lane gets it only through its own seat's
`extensionTools`, never from `defaultExtensionTools`. The grant groups reads and facts a seat could
already gather with its own tools rather than bypassing them; the owners in the owners table still decide
what may change.

Helpers, Python (`py`): `frank.tool(name, **args)` calls a host tool and returns its text, raising
`ToolError` on an error. An error result includes the output the cell printed before the error. The `frank` module is on the kernel's path, so a cell that calls it starts
with `import frank`; `read`, `write`, `env`, `output` and `display` are builtins and need no import.
Builtins `read(path, offset, limit)`, `write(path, content)`,
`env(key, value)`, `output(*ids)` (reads a Frank read handle) and `display` (an image). `frank.tool`
works only inside a cell.

`frank.tools([(name, args), ...], concurrency=N)` runs a batch of host tool calls and returns their
results in input order. Before it runs anything, the kernel asks the host which calls are
concurrency-safe (`frank/tools/concurrency`, the same flag the model's own batches use). A call the
host marks unsafe, such as `bash`, runs alone after the calls before it; safe calls between two unsafe
ones run together. A failed call returns `{"tool", "error"}` and does not raise.
Calls whose `path` argument matches run one after another in input order. The cap is
`loop.maxParallelToolCalls`; `concurrency` can only lower it. Each call prints one line. Every call
goes through `frank/tools/call`, so permission and deny checks still apply. The cell timeout
(`eval.cellTimeoutSecs`) still counts batch time. JavaScript does not have this helper yet.

Helpers, JavaScript (`js`): `console.log`, `read(path, {offset, limit})`, `write(path, data)`,
`env(key, value)`, `output(...ids, {offset, limit})`, and `await frank.tool(name, args)`.

The JavaScript runtime also exposes `frank.config` for settings:

- `await frank.config.schema(prefix)` and `await frank.config.get(prefix)` return JSON
  (`{schema_version: 1, settings: [...]}`) and are read-only. Both work inside a lane.
- `await frank.config.set(changes, opts)` runs the same Rust config-change API as
  `frank config set` (same target-file choice, `--file` rules, nested row fields, validation
  and backups). `changes` is an object map (`{"task.presets.demo.effort": "high"}`) or a list
  of `[key, value]` pairs; `opts` is `{dryRun?: boolean, file?: string}`. It resolves to
  `{applied, dryRun, files, changes, apply}`, where each entry of `changes` and the top-level
  `apply` carry `apply` timing (the `takes_effect` label, so a caller knows whether a
  `/reload`, new agent or restart is needed). Failures reject with `ConfigError`.

Lane boundary: inside a lane, `frank.config.set` is refused with a permission error
(`frank.config.set is not available in a lane; use frank config set from the terminal`)
regardless of the eval sandbox setting (`sandbox.mode` or `eval.laneSandbox`), so a lane can
never rewrite the shared global settings. Only the root chat's own `eval` can call `set`.

Kernel limits: `eval.cellTimeoutSecs` (default 300) interrupts a cell that runs longer; a cell
interrupted at its budget reports `cell timed out after N s`. A host call that outlives the cell
budget (for example a `tools/call` the kernel cannot interrupt) fails naming the cell budget,
not MCP: `request timed out after Nms`, where N is `eval.cellTimeoutSecs` plus
`eval.interruptEscalationMs`. `eval.interruptEscalationMs` (default 5000) is the grace an
interrupted kernel gets before it is killed. Output reaches the chat in batches about every 50 ms. Settings: `eval.python`, `eval.js`,
`eval.pythonInterpreter`, `eval.jsRuntime`, `eval.pythonTools`, `eval.jsTools` (which expose a
kernel's own tools by name). With `sandbox.mode` on, every kernel, the root chat's included, runs in the box `bash` gets (`workspace-write`, or `bubblewrap` when `sandbox.mode` is `bubblewrap`), and `eval.laneSandbox` matters only when the mode is `off` (see [settings.md](settings.md#keys)). With the box off, `project` asks before every eval call (see [When Frank asks](#when-frank-asks)).

# `edit`

`edit` takes one of four forms: `edits` (a list of `oldText`/`newText` replacements in `path`),
`patch`, `anchor` or `input`. A blank `patch`, `anchor` or `input` string counts as absent, so a
call that sends `edits` with `"anchor": ""`, `"input": ""` and `"patch": ""` runs the edits. Two
or more non-blank forms in one call are refused with "send one of edits, patch, anchor or input".
For one replacement, send `path`, `oldText` and `newText` at the top level with no `edits` array.
The offered schema does not list `input`; a call that sends it is still accepted.
`edit` takes plain paths only: an address such as `local://` is refused as [`write`](#write) refuses
it, both as the file to edit and as an `MV` destination.

In the `patch` form a hunk header may carry line numbers (`@@ -a,b +c,d @@`, where the old lines
must sit exactly there) or none (`@@` alone, or `@@ some context text`, the text being ignored). A
hunk with no numbers is placed by its context and removed lines, which must match whole lines in
exactly one place in the file (exactly first, then loosely as `oldText` is). No match or more than
one match is refused, the latter asking for more context. So a hunk of added lines only is refused
unless the file is empty. Context lines keep the file's own text. Such a hunk runs to the next hunk
header, a line starting `*** ` or the end of the patch; empty lines at its end are ignored, and
one with no lines is refused. A patch with no hunk line is refused with `patch contains no hunks`.

No part of a patch is dropped: a line the tool would skip refuses the whole patch, names the line
number and writes nothing. Outside a hunk these may stand: blank lines, `---`, a `--- ` line
followed by its `+++ ` line, git's `diff`, `index`, mode, similarity, rename and copy lines, `***
Begin Patch`, `*** Update File:`, `*** End Patch`, `*** End of File` and the `-- ` signature
`git format-patch` ends with. Before the first hunk header prose such as a commit message may also
stand, as long as no line of it starts with `-`, `+` or another `*** ` marker. A second
`*** Update File:` is refused: send one patch per file.

`oldText` is matched exactly first; if it is absent, it is matched loosely (Unicode NFKC, trailing
whitespace per line ignored, smart quotes, dashes and special spaces folded to ASCII). Only the
matched text is replaced; every other byte of the file, including the rest of the same line, is
kept as it was. A loose match that would start or end inside an expanded or composed character is
reported as not found. `oldText` that matches more than once (exactly, or loosely when there is no
exact match) is refused.

The seat write scope in
`write(glob)` form applies to `edit` too (see Seat write scope below).

When `oldText` is not found, the error shows the closest lines of the file and their line numbers,
if they are at least 60% similar. For several edits it is about the entry that failed. It says so
when `newText` is already in the file. A near match is only shown, never applied. An `oldText` that
matches more than once keeps its own error. The hint is left out for a file over 512 KiB, an
`oldText` over 64 KiB, or a file `read` would refuse. Long lines are cut as `read` cuts them
(`read.maxLineWidth`) and secrets are masked as in any tool result. Setting: `read.editHintLines`.

# `find`

`find` lists workspace files. Its search fields are `pattern` (a glob, newest first), `fuzzy` (a
file-name ranking), `query` (a plain-language search judged by a model) and `path`. A call must give
at least one of them or `grepKeywords`. An empty string in a search field (`pattern`, `fuzzy`, `query` or
`path`) means absent, so a call that fills every field and leaves the unused ones `""` runs the search it
named; two non-empty search fields are still refused. `grepKeywords` (array of strings) adds terms to the keyword
pre-filter of a `query` search. A `query`'s keywords are its phrases in double or single quotes kept
whole, then its lowercase words of two or more characters with stopwords and pure numbers
dropped; an apostrophe inside a word such as `what's` does not open a quote, and a quote with no
partner is a word break. When that and `grepKeywords` leave nothing (only stopwords, numbers or
single characters), every word of the query is a keyword, so only a query with no word at all is
refused. A keyword of one or two bytes counts only where it is not glued to more letters or digits
(`db` hits `db_path` but not `feedback` or `metricsDb`), in file text and in paths. However many
files match, the judge reads at most `find.candidateFiles` of them. A call whose only search field is `grepKeywords` is refused before
the tool runs, and the refusal names `query`. Keywords are never applied to a `pattern` or `fuzzy`
listing. Trip: a call still running after `bash.asyncThresholdSecs` moves to a background job, as a
`bash` command does; the call replies with the job id and `jobs` reads it. Use `grep` for file
contents and `ls` for one directory. A semantic `query` stops ranking after reading
`find.maxRankBytes` bytes (default 67108864) across all candidate files, or after
`tools.walkDeadlineSecs` (default 30) since ranking started; it ranks and judges the files read
so far and the result carries a line starting `partial: scanned <N> files / <M> bytes in <T> ms`
naming which limit was reached (`find.maxRankBytes` or `tools.walkDeadlineSecs`). Cancellation
is checked while files are read, and a binary file stops at its first NUL byte. Settings: `find.judgeModel`, `find.timeoutSecs`,
`find.threshold`, `find.maxDepth`, `find.candidateFiles`, `find.maxRankBytes`.

A `pattern` with no `/` matches names. One with a `/` matches the path from the session directory
through the search directory to the entry (a search directory outside the session directory
contributes the longest tail of its path that the pattern's leading parts spell, else only its own
name), at any depth, so it may repeat the directory it searches, and for a search directory inside the
session directory no name above the session directory can match; one starting with `/` matches the absolute path. A search path that is a file returns that file alone, matched as an entry of its directory would be. A search
directory that is a symlink is searched at its target on this machine; on a guest host it is an error. Links below
the search directory are listed and not followed. A search directory that cannot be read is an error. Unreadable directories below it are skipped, and a
notice gives their count.

A local walk takes one of the `tools.walkConcurrency` (default 2) slots that every `find` and `grep` of the
process shares, and a call with no free slot waits. The result of a call that waited records the wait in milliseconds
as `details.walkWaitMs`, which the model does not read; a call that did not wait has no such key, and a call moved
to a background job or failed with an error keeps none. A walk still running `tools.walkDeadlineSecs` (default 30)
after it gets its slot stops, and the result, listed, ranked or judged from what was visited, carries
`Walk deadline tools.walkDeadlineSecs (<n> s) reached, so results are partial.` with advice to narrow the
search; with nothing to list from a `pattern` or `fuzzy` search it says `No files found in the part walked`.
A guest (ssh) walk has neither limit.

# `grep`

Searches file contents. Input: `pattern` (required; a regex, or literal text with `literal`), `path`
(one or more, separated by `;`; defaults to the working directory), `glob` (a file filter such as
`*.ts`), `ignoreCase` (the search is case-sensitive by default), `literal`, `mode` (`content` default, `count`,
`filesWithMatches`), `context`, `limit` (default is the grep limit), `skip`, `gitignore`. The offered
schema does not list `case`; a call that sends it is still accepted. When a `path` list has a missing
entry and another exists, the call searches the ones that exist and ends with
`[Path not found, not searched: <paths>]`; with no match that line comes first, because absence in a
missing path was not shown. The call fails only when no listed path exists. A list separated by commas or by spaces
is split the same way: commas first, then spaces when at most one word names no path. `path` also takes the [addresses](#read)
`read` takes where they stand for a file or folder, such as `artifact://frank-result-<hex>` for a saved
result, alone or in a `;` list; matches print the address, not the file's path on disk. Addresses whose
content has no file, such as `agent://<id>`, are searched as text. A `content` result ends before the match
that would take its rows past `[tools] maxBytes`, and closes with
`[<size> limit reached after <n> matches, so more matches exist. Repeat the same call with skip=<n> to carry on]`;
that call returns the matches that follow. When the match limit, the read limit or the walk deadline
also stopped the search, the line ends with `. Not searched to the end: <paths>`. A first match that is
too large alone is cut, and the spill file holds all of it with its context. Trip: in
`count` mode `limit` and `skip` do not apply, and every file is read, up to the read limit or the walk deadline below.
Trip: a call still running
after `bash.asyncThresholdSecs` moves to a background job, as a `bash` command does; the call
replies with the job id and `jobs` reads it. A walk skips the daemon's live databases (the session
index and the sessions archive) and their `-wal`, `-shm` and `-journal` sidecars silently; naming one
of those files or a symlink to it as `path` is refused with an error. Use `ast_grep` when the match
depends on syntax rather than text. A file with a line too long for the `grepHeapLimitBytes` line
buffer is searched with no limit, one such file at a time in the process, so concurrent
searches wait for each other there. A file's result does not depend on the files searched before it.
One call reads at most `tools.grepMaxReadBytes` bytes (default 268435456, 256 MiB) across all of its
`path` entries, in every mode; a binary file counts only what is read before its first NUL byte. A
call that has more to read stops there, returns the matches found so far and appends
`[Read limit tools.grepMaxReadBytes reached after searching <size> in <n> files, so results are partial. Narrow the path or glob]`;
with no match it says `No matches found in the part searched`. Settings: `tools.grepMaxReadBytes`
and the tool limits in `[tools]` of `assets/config/app.toml`. When a search has a match and some paths could not be read, the result says how many and names the first three; with no match, those errors fail the call unless the read limit or the walk deadline stopped the search.
A call whose `path` names only regular files starts at once and takes no slot; it keeps the read limit, the walk
deadline and cancellation. Any other call, with a directory or no `path`, takes one of the `tools.walkConcurrency`
(default 2) slots that every `find` and `grep` of the process shares, and waits while none is free. The result of a
call that waited records the wait in milliseconds as `details.walkWaitMs`, as `find`'s does. A search still running `tools.walkDeadlineSecs` (default 30) after it
starts, across all of its `path` entries, stops, returns the matches found so far and appends
`Walk deadline tools.walkDeadlineSecs (<n> s) reached, so results are partial. Narrow the path or glob`;
with no match it says `No matches found in the part searched`.

# `read`

Reads a file, or several separated by `;` in `path`. Input: `path` (required), `offset` (1-based
line to start at), `limit` (most lines), `summary` (folds long function bodies and comment blocks to a
skeleton (signatures, doc lines and class or impl members stay): a first line `[summary: <language>, <N>
lines elided]`, then `[N lines elided]` in place of each folded block; Rust, JavaScript, TypeScript, Tsx,
Python, Bash and JSON fold, while TOML and YAML never fold; a file with no configured language or one
that does not parse cleanly comes back whole; folded output has no line numbers and `offset`/`limit`
count folded lines), `page` (a page of a `frank-result-<hex>` spilled result,
1-based; a character that crosses a page edge is whole on the page it starts on). A path that is not
a regular file (a directory, FIFO/named pipe, socket or device; a symlink is followed to its target)
is refused immediately with an error `cannot read <path>: not a regular file` rather than opened, so
a named pipe cannot block a read. Images, notebooks, SQLite files (other than the daemon's live
databases) and archives are read through the same tool.
A container path is cut after each archive or database extension that `:` or `?` follows, and the
shortest container that is a file wins, so a member name or SQL query may hold such an extension
itself. A SQLite query (`db:table?…` or `db?q=…`) returns 20 rows unless `limit=` says
otherwise, at most `read.sqliteRowsMax`; `limit=0` returns no rows, only the table header. When it
shows rows and more follow, it says `[Showing rows A-B; more rows follow. Add limit= and offset=]`.
A hard-link or symlink archive member is an error that names the link's target. `:raw` on a member
or table returns its text verbatim.
A read of a live database (the session index or the sessions archive), a
sidecar or a rebuilt copy is refused with an error, including through a symlink or hard link. The tools
`frank mcp serve` offers refuse them the same way. A process refuses every live
database it has named since it started: after `sessionSearch.archivePath` changes in a running
daemon, lanes started before and after the change refuse the old archive, and both refuse the new one
once a lane has started on it. On the
daemon, a local read runs that refusal and the file read together on the blocking pool, so a slow stat
does not stall the daemon's thread and a cancelled read returns at once. Trip: a
`summary` read hides bodies, so read with `offset` and `limit` before editing a function. Each read
records a version that `snapshot` can list and restore. Trip: a file read still running after
`bash.asyncThresholdSecs` moves to a background job, as a `bash` command does; the call replies
with the job id and `jobs` reads it. A read of an http(s) URL goes through `webfetch` and stays in
the call. A read of `agent://<id>` answers a settled child only: it returns the child's result once
the child has settled, and is refused while the child runs, the error naming the child's lane. That
refusal never blocks, and the result also arrives as a message when the child settles. Live progress
on a running child is `frank lane show <lane> --json` (its state) and `frank lane show <lane>` (its
transcript so far); `frank lane show <lane> --report` prints the report once it settles. Repeating
the `agent://<id>` read while the child runs cannot succeed. Settings: `read.maxLineWidth`,
`read.maxImageDimension`, `read.maxImageBytes`, `read.sqliteRowsMax`, `read.archiveMemberMaxBytes`,
`read.summaryBodyLines`, `read.summaryCommentLines`, `read.snapshotVersions`.

The chat's Read card numbers the lines it shows and ends at the file's last line: the file's final
newline draws no empty numbered row, while a blank last line (two newlines at the end) keeps its
number.

Line selectors end a path or address (`src/a.rs:10-40`); `offset` and `limit` then count the picked
lines:

- `:N` (line N to the end), `:N-M` or `:N..M`, `:N+K` (K lines from N), `:N-` or `:N..`, `:-N` (the
  last N, where a final newline counts as one empty last line); each line number may carry an `L`
  (`:L10-L40`).
- `:1,5,10-12`: several spans; a bare number in a list is that one line.
- `:raw`: the file's text verbatim, alone or with one range or tail (`:raw:10-40`; `:raw:N` is line N
  only).
- `:conflicts`: lists a file's merge conflicts and gives each an id.

SQLite files (`.db`, `.db3`, `.sqlite`, `.sqlite3`) and archives (`.zip`, `.tar`, `.tar.gz`, `.tgz`):

- `x.db`: tables and row counts. `x.db:table`: schema and 5 rows. `x.db:table:key`: the row with that
  primary key, or rowid when the table has no single-column key.
- `x.db:table?limit=&offset=&order=col:desc&where=`: rows. `x.db?q=SELECT ...`: a read-only query
  (both are URL-decoded, so write `+` as `%2B` and `&` as `%26`).
- `x.zip`: the member names. `x.zip:dir/file`: one UTF-8 member.

Addresses:

- `docs://<page>`, `docs://<page>#<anchor>` (the section from the heading with that GitHub
  anchor to the next heading of the same or a higher level; line selectors count within it; an
  unknown anchor lists the headings). `docs://` alone errors with the page list.
- `artifact://<handle>`: a saved artifact. `local://<path>`: a file under the session's local root.
- `proc://`: background jobs and services; `proc://<id>`: one, with its output.
- `fr://`: the tool devices; `fr://<name>`: one device's docs and schema.
- `skill://<name>[/<path>]`, `rule://<name>`; `memory://` (newest entries), `memory://<keyword>`.
- `agent://<id>/<field>`: one field of a child's structured result. `history://<id>`: its transcript.
- `conflict://<N>`, or `/ours`, `/theirs`, `/base` after it: one listed conflict; takes no `:` selector.

# `write`

Writes a file, a SQLite row, an archive member, a resolved merge-conflict block, or a message to a
running child. Forms of `path`: a plain path; `database.db:table` inserts a row; `database.db:table:key`
updates or deletes one; `bundle.zip:path/in/archive` replaces or adds an archive member;
`conflict://<N>` or `conflict://*` replaces the marker block that `read <path>:conflicts` registered;
`agent://<child-id>` sends a message to a running child (steers or revives it); `fr://<name>` runs a
tool device; `proc://` is a background process path. Any other `<scheme>://` path, such as
`local://`, `artifact://`, `docs://` or `skill://`, is an address that cannot be written: it is
refused with these forms and no file is made. `file://` is a plain path. Trip: `write` checks a seat's write scope, so a
seat without the path in its scope is refused. Settings: `tools.write.host`, `tools.writeScopeRoots`,
`read.requireBeforeWrite` (`false` turns the check below off).

A write through symlinks goes to the file the chain names, also when that file does not exist yet,
and the links stay links. The part of that path that exists takes its spelling on disk, so on a
case-insensitive filesystem a link target spelled in another letter case names the same file. The
seat write scope, /freeze and the sandbox's working-directory check judge that path; a link that
really leaves the directory is refused. A link loop is refused.

Replacing an existing non-empty file needs one of three things. `read` has shown this session
every line of the file's current text, this session last wrote or edited the file (`write`,
`edit`, a resolved conflict or a `snapshot` restore), or a plain `cat` printed it whole (below).
Partial reads add up. Lines that a summary
folded or that were cut at the column width do not count until they are read;
`<path>:<a>-<b>:raw` shows a cut line whole. A
file that changed on disk since must be read again.

The one `bash` command that counts is a single `cat` of literal file paths, such as `cat a.txt
src/b.rs`: no flag, quote, pipe, redirect, variable, glob or second command. It must have exited 0,
and the result it returned to the model must equal the current bytes of the listed files one
after another. As with a `read`, pruning that later shortens the old result in the live context
does not undo this; a result that a compaction has dropped from the session's context no longer
counts. Output that was cut, minified, masked, withheld or changed by a hook differs, and so
does a file changed since, so all of these are refused. `grep` and every other command do not count.

The refusal is one line naming the file, its line count and the first lines not seen. It changes
nothing. A file that is not UTF-8 text, or is over `read.snapshotMaxBytes`, cannot be read into the
record, so the refusal says to move or delete it first. The record belongs to the session, so it
survives a compaction, a resume and a daemon restart. A lane or a fork has its own. `frank mcp
serve` has no session, so its record lasts as long as its process. The record is dropped with the
scratch directory's sweep, after which one read restores it. When `tools.write.host` and
`tools.read.host` name different machines whose copies differ, `read` cannot satisfy the check: use
`edit`, or turn the check off. New and empty files, SQLite
rows, archive members, `conflict://`, `agent://`, `proc://` and `fr://` are not checked.

## Reviving a child

- A child is revived when a message reaches it after its lane ended. A revived lane keeps the setup (profile) it started on, from its row. `message_child` in `crates/frank-tools-lanes/src/tools/task/revive.rs` steers a live lane and revives a finished one from its saved transcript.
- The revived run launches on the model the child's task item NAMED. That model is the `model` of the child's Start record in `crates/frank-archive/src/child_ledger.rs`. The result model of the earlier run is never used.
- A child that named no model keeps its seat's chain. Auto-revive restarts a failed lane on the model its row ran on (`revive_failed` in `crates/frank-daemon/src/lanes/runtime/revival.rs`).
- A child that named model X and fails with a provider error is not substituted. The daemon's auto-restart restarts a failed `task` child on X, keeping its agent identity (`restart_due` and `revive_failed` in `crates/frank-daemon/src/lanes/runtime/revival.rs`); a later message to the child goes to its newest lane.
- A restart of a task child (auto-revive, reviewer rework, verdict retry) checks the type's on/off state the same way a fresh spawn does.

# `ls`

Lists one directory. Input: `path` (default the working directory), `limit` (default is the ls
limit). Directories are marked with a `/` suffix; a link whose target cannot be read is listed by its
plain name. Use `find` with a `pattern` glob to match names across directories.
Settings: the tool limits in `tools.*`.

# `bash`

Runs a shell command. Input: `command` (required), `cwd` (relative to the working directory by
default), `timeout` (seconds; `0` removes the deadline; use it, not the `timeout` command, which macOS lacks), `env` (string map), `suppressOutput` (run it
and reply one line), `pty` (run under a pseudo-terminal), `name` (a supervised service, reached as
`proc://<name>`), `ready` (conditions a named service must meet: `port`, `host`, `log` regex, `timeout`; in `log`, `^` and `$` match at line ends, with LF or CRLF; `port` must be free before the start),
and `async` (a boolean: run in the background and return a job id). Trip: a call with no `timeout` gets
`bash.defaultTimeoutSecs` (300) as its foreground window; a command still running after
`bash.asyncThresholdSecs` (60) moves to a background job, and `jobs` reads it. A call with no `timeout`
still running at that default window also moves to a background job with its output so far instead of
being killed; the job gets one more `bash.defaultTimeoutSecs` window before it is ended, so a search
with no end cannot live on for hours. An explicit `timeout` is still a hard kill at that limit. Only a
seat with the `jobs` tool gets that move: a seat without it keeps its command in the foreground however
long it runs (its `timeout` still ends it), and `async: true`
needs the `jobs` tool. A plain local command always runs as a recorded job: when
`bash.maxJobs` is full it stays in the foreground, does not count toward the limit and is never moved to the
background; cancel kills it like any foreground command. `async: true` past the limit is refused and names
`bash.maxJobs`. A `pty: true` command is recorded but waits in the foreground and does not count toward the
limit. A redirect that writes a file is refused in a
seat with a scoped `write`, with the reply naming `edit`. The one exception is a redirect or `tee` whose every output target is a literal path under `/tmp/` or `/private/tmp/` (for example `> /tmp/out.txt` or `| tee /tmp/out.txt`); `/dev/null` also passes. The exception does not cover `/tmp/frank-land`, `/tmp/frank-build-slots` or `/tmp/frank-daemon-machine.guard`, and a `..`, a `$` variable, a wildcard, or a second redirect to another path still refuses. A link maker in the same command (`cp`, `ditto`, `install`, `ln`) is allowed only when every destination it names is a literal path under the temp folder that no write target or other destination lies at or under; `mv`, `tar`, `unzip`, `rsync` and an unknown or relative destination still refuse. A quoted `>`, a comparison and a here-document body are not redirects: when the command's quoted text cannot be run as code, the redirects the gate parsed decide the shipped redirect rule (a literal script file run by `bash` or `sh` counts as unread code of its own); gate-denies.md lists what keeps the raw-text answer. A `tee` behind a wrapper (`echo x | sudo tee /etc/hosts`, `timeout 5 tee out.txt > /tmp/log`) is read as a `tee`, so its operand is checked too. A command that makes a link (`ln`, `cp`, `mv`, `tar` and the like) refuses the exception (`mkdir` does not), so `ln -s /etc /tmp/e && echo x > /tmp/e/hosts` still refuses. A command that runs a shell passes only when the shell runs a literal script file with no option before it (`bash tests/a.sh > /tmp/a.log 2>&1`); `bash -c`, a shell with no script, a script named by a variable, a `/dev/` or `/proc/` path and a script under the temp folder still refuse. No variable expansion is intended: `> $TMPDIR/out.txt` refuses, so write the literal path. The shipped `safety.bashRefuse` list also
refuses writing a file from python (`write_text`, `write_bytes`, or `open` with a quoted `w`, `a`, `x`
or `r+` mode, or an unquoted mode argument that starts with `w`, `a` or `x`, such as `write_mode` or
`args.mode`; a mode held in a variable with another first letter, such as `mode`, is not seen, and a
read such as `open(os.path.join(root, "assets/texts/docs.md"))` is not refused). The tool's description names no file tool, because seats differ in the ones they
have: it says to use the seat's own, and that cut output is saved to a file the result names, so no
scratch redirect is needed. It also says that a shell redirect or `tee` to a file in the temporary folder (for example `> /tmp/out.txt`) is allowed, and that inside a command line the repository is searched with
`git grep -n --untracked` (it says a plain `grep` on a named file is fine, and to search a folder only with the `grep` tool or `git grep` inside a repo, never shell `grep -r` or `rg` on a folder; the gate still refuses a recursive search of `~/.frank` and a text search of a `.sqlite` or `.db` file), and that `rm -rf` takes literal
paths in a call of its own, never a variable or a glob. Use a dedicated tool when one exists:
`bash.interceptorEnabled` refuses `cat`, `grep`, `find` and `sed -i` when that tool is active.
Settings: `bash.defaultTimeoutSecs`, `bash.asyncThresholdSecs`, `bash.maxJobs`, `bash.withholdEnv`
(which also covers the [`eval`](#eval) kernels), `safety.bashRefuse`.

A local shell removes the names its policy unsets (a lane's `FRANK_CODING_AGENT_DIR`, for one)
before it applies the env pairs it was given, so a name the call passes explicitly,
`FRANK_CODING_AGENT_DIR` included, is kept in that call's shell; one only the daemon inherited
stays unset.

A read-only lane (the verifier seat) may run any git command whose repository really lies inside its own scratch folder (`FRANK_SCRATCH`, `<lane folder>/tmp`) or in a folder under a temp root (`/tmp`, `/private/tmp`, minus the reserved `frank-land`, `frank-build-slots` and `frank-daemon-machine.guard`). The decision reads the resolved path of the git directory, its common dir, any linked worktree's `.git` file and the work tree, following `cd`, `git -C`, `--git-dir` and `--work-tree` in the command, not the words of the command; the directory is resolved per shell scope, so a `cd` before a pipeline or a `2>&1` reaches the later commands of the line while a `cd` inside a subshell, command substitution or pipeline component does not carry out. A redirect in the git segment (`2>&1`, `> file`, `< file`) is not an argument of git, simple literal assignments (`S=/tmp/x; git -C $S init`, `cd $S`) are followed, and a git program named by an absolute path (`/usr/bin/git`) is git. A folder the same line makes with a plain `mkdir` inside those roots or with an allowed `git init`, `git clone` or `git worktree add` counts as existing for the later commands of that line. A `git init` or `git clone` target, a `git worktree add`/`move` path, a `git bundle` file and a `git config --file` path must resolve inside those roots, and a scratch folder or its lane folder that is a symlink turns the allowance off. `git bundle list-heads` needs no repository in the current directory; `git bundle create` and `verify` do, inside those roots. `git push` and `git send-pack` are always refused, and so is every git command whose repository resolves to the project's checkout, another lane's worktree, the agent folder or any other path outside those roots; a scratch checkout whose `.git` points back into a project checkout is refused by the same rule. Only the local git ops the guard names run in a scratch repository, including `git bundle create`, `verify` and `list-heads` and `git fast-import`, with any option that names another path checked against the roots (`--output`, `-o`, `--file`, `--separate-git-dir`, `--directory`, `--export-marks`, `--import-marks`, `--import-marks-if-exists`, `--export-pack-edges`), and `--upload-pack`, `--receive-pack`, `--exec` and `--unsafe-paths` are refused; so are `git fast-import` options that let its stream name paths outside the roots (`--allow-unsafe-features`, `--relative-marks`, `--rewrite-submodules-from`, `--rewrite-submodules-to`). A `-c` or `--config-env` setting is allowed only when it is one that cannot run a program (`user.name` and `user.email` among them). A word holding an expansion other than `$FRANK_SCRATCH` or one of those literal variables, and a line that assigns or unsets a `GIT_*`, `PATH`, `FRANK_SCRATCH`, `TMPDIR` or `HOME` variable, turns the allowance off; so does a call environment that names any `GIT_*` variable, and a `GIT_*` variable the daemon's inherited environment holds that the lane does not set. Every other git line is judged as before.

The bash tool sets no `GREP_OPTIONS`. On macOS, BSD `grep -r` blocks on a named pipe with no writer, so a probe must remove the FIFOs it makes. A pipe named as an operand (`grep x <(cmd)`) is read normally.

On macOS, a simple `cat -A` (on its own, or a member of an `&&`, `||`, `;`, `&`, `|` or newline
list) that uses the system `cat` is run as `cat -et` with a note line. The rewrite reads the option
words directly after `cat`: a quoted `cat` or option, a `PATH=` assignment, here-documents,
command substitutions, compound commands and anything it cannot read run as written. This applies
to local commands only (not ssh, not `!`), and `sandbox.rewriteCat = false` turns it off.

The shell of a foreground call, a job or a service is forked on the blocking pool, so the daemon loop
is not held for the fork. Its session, limits, priority and lane owner token are the same, on Linux too.
Every descriptor from 3 up other than 63 (the lane owner token) is close-on-exec, so stdio and that token
are all it inherits.

# `jobs`

Manages background jobs and named services: the jobs a `bash`, `grep`, `find` or `read` call moves
to the background, and the services `bash` names with `name`. Input: `action` (required; `list`,
`status`, `output`, `wait` or `cancel`), `jobId` (defaults to the newest job), `maxWaitSeconds` (for `wait`;
default `bash.jobWaitDefaultSecs`, capped at `bash.jobWaitMaxSecs`), `maxBytes` (keep at most this
many bytes of output, counted from the end). Use `jobs` with `wait` to wait on a background call;
use `wait` when there is no job to name. A `wait` on a job also ends when one of this agent's child lanes settles: the answer says a child's result arrived and that the job is still running, and the job keeps running to its own end. A job's end and a broadcast or another agent's message do not end it. A yield seat's lane does not need either: while one of its
background jobs runs (only a seat with the `jobs` tool can move a `bash` command to the background) the daemon holds the lane open, up to `lanes.yieldJobWaitSecs` (3600), and
starts the lane's next turn with the job's completion notice when it exits. A job still running at
that bound is stopped, and its output reaches the lane in that wake turn. So a lane with nothing
else to do ends its turn instead of blocking on the job, and `jobs` with `output` reads what the job
has printed so far without blocking. The capture of a job that still runs, whether `jobs`, `proc://`
or a service's `ready.log` reads it, is read on the blocking pool, so a slow disk does not hold the
daemon loop; a `jobs` or `proc://` read that does not end within `bash.jobWaitMaxSecs` shows
`[capture unreadable: ...]`. Settings: `bash.maxJobs`, `bash.jobOutputMaxBytes`,
`bash.jobWaitMaxSecs`, `bash.killGraceMs`, `lanes.yieldJobWaitSecs`.

Job command text in start, background, cancel, status/list and `proc://` replies is limited to the
first 120 characters followed by `…` when the command is longer. The full command remains available
in the `command` field of `jobs action status` result details and in raw hub/panel job payloads.

A job that `frank daemon stop --force` killed reads as was ended by signal SIGTERM (exit code 143), or
SIGKILL (exit code 137) when it took SIGKILL, after the next start, never as exited 0; see
`docs/daemon.md`.

A job's command ended by a signal never reads `exited 0`. A cancel or a timeout reads cancelled or
timed out. A shell ended from outside by HUP, INT, PIPE, ALRM, TERM, USR1, USR2, XCPU, XFSZ or
VTALRM records 128 plus the signal number as a signalled end and still dies by that signal; a shell
ended by SIGKILL or a crash signal is recorded by the daemon that owns the shell. A command that
traps the signal itself keeps the status it exits with. A shell waiting on a foreground child acts
on a signal sent to the shell alone after that child ends; a signal to the whole process group
reaches both at once. A shell ended by SIGKILL after a full daemon restart, which left no exit
status, reads `ended with no exit status and may not have finished`.

A job whose command has ended but whose output is still being read (a slow disk) still owes its
completion. The turn waits for that read after each reply and its tool results, before it takes the
finished jobs' notices, so the notice arrives before the turn ends or the next call is made. A job
that is still running is not waited for. A read that has not ended after `bash.jobWaitMaxSecs` is
given up: the job settles and its notice carries `[capture unreadable: …]` in place of the output.

A lane's job that ends after the turn's last look at its jobs, while a Stop hook runs, is not lost:
a lane with or without `yield` starts one more turn with the notice, and the Stop hooks run again at
the end of that turn. Each job is reported once, so this ends when no finished job is left. A job
still running when a lane without `yield` ends is stopped, as before.

A job counts as reported in its journal only once the transcript holds its notice. A daemon that
stops after a turn took the notice and before the transcript had it, for example while the turn is
still compacting, tells the job again after the restart.

# `wait`

Waits only when blocked with nothing else to do. Input: `jobId` (a background job, as `jobs` names it)
or `seconds` (without a job, the seconds to block). It returns at once when the job has already
finished, and a queued message ends the wait. Waits are capped at `bash.jobWaitMaxSecs`. For a job's
output and state, `jobs` is the tool; `wait` only blocks. A lane that would block only for its own
background job ends its turn instead: the daemon wakes it with the job's completion notice, so the
block buys nothing that ending the turn does not.

# `todo`

Tracks the run's phased checklist. One op per call. Input: `op` (required; `init`, `start`, `done`,
`rm`, `drop`, `block`, `unblock`, `append`, `view`), `list` (phases for `init`, each with `phase` and
`items`), `items` (flat tasks for `init` or `append`), `task`, `phase` (the phase `append` adds to, or
the one an op targets), `reason` (the note for `block` or `drop`, and for an agent's `rm`). Trip: an
`append` with an omitted or empty `phase` adds to the phase holding the in-progress task, or to the
last phase when no task is in progress, and the successful reply names the inferred phase. An explicit
`phase` is unchanged. With no phase to inherit (an empty list), an `items` append goes to the default phase, as a
bare `items` init does. An `append` with only `task` adds that one item; an `append` with `list` adds each entry's
items to its named phase. A call refused by the live apply adds nothing, on a reopened chat's rebuild too. `block` or `unblock` naming one task
whose status the op does not apply to (a completed or abandoned task for `block`, anything but blocked
for `unblock`) is refused with `Cannot {op} "{task}": it is {status}.` and changes nothing; a call
naming a phase skips those tasks and still succeeds; a call naming neither task nor phase is refused.
Close a row in the turn its result
lands.

On an agent's list, `rm` takes only finished items off: an unfinished one stays, marked dropped with the call's
reason, and the result line says `dropped`. A `drop` that names no task leaves the agent's finished items done.
In a chat you talk to, `rm` removes any item.

An agent that hands in or stops still owes the items it dropped or blocked, like its open ones: it is held as
`todo.reminders` says, and the refusal names each item, its state and reason, and what is unchecked. The skip
stands when someone else checks the work:

- the report opens with `BLOCKED`;
- the brief says the parent checks the branch, says the agent edits its parent's checkout, or carries the
  line that no review runs;
- the report opens `READY <sha>` and the agent's own reviewer and verifier passed that commit, by the check
  landing uses (a verifier is always needed; a change that needs no reviewer passes without one);
- the report opens `ROUTINE` or `ALREADY-FIXED` and names a commit that is already on the trunk.

Any other report is refused, a research report too: the agent does the item and marks it done, or hands in
`BLOCKED`. The last two checks run git off the daemon's main thread, only when an item was skipped, and write one
line to stderr with how long they took. Of a named commit, only that the trunk holds it is checked, not that it
does the work. An item marked `done` that was not done is not seen. A lane's second `init` keeps each
unfinished item the new list leaves out, marked dropped with the reason `left out by a new list`, so the
hand-in still names it; a root chat's list is still replaced by a second `init`.

When a hand-in is accepted while the job still has dropped or blocked items, the result names each one in a
`Todo items left unfinished:` block after the opening line, with its state and the reason given, when one was given. A job with nothing dropped or
blocked gets no such block.

In a standing chat, `init` also replaces the shared list the standing chats keep
(`<agent_dir>/root-todo.json`), as it replaces the chat's own. A standing chat is a root chat whose session name
(`/name`, `--name`) is listed in the `todo.standingChats` setting (default `main`, the main chat's name), not a
chat registered with `frank roots` (`roots.toml`). A chat registered with `frank roots` owns its list by its
session: on the switch off the shared list it starts with the items its own `todo` calls named, otherwise empty. When that drops an item, the list as it
was is first written beside it as `root-todo.json.bak-<UTC time>`; to undo, copy it back. An item
another chat added, or added again, after this chat last read the shared list stays, and so does one
another chat reopened after this chat closed it. A standing chat takes the shared list once when it
opens, writing its sidecar, and folds each later change into the shared list under its lock.
`frank todos clear` empties the shared list from a shell (`docs/cli-subcommands.md`); a later call in a
standing chat that was open then adds only what is new or reopened, never its old copy. Backups are not
pruned. Lanes, print runs and `--no-session` runs never read or touch the shared list.

The tool description also tells the model these habits: `todo` never takes a turn of its own and is
sent in the same response as the next real tool call; `init` before work for three or more steps, a
requested task set or new instructions (`append` while the list still has open items); one task for
every item the user gave; `done` in the same response as the next real tool call, in phase order; `drop` only what
turned out not to be needed, with a `reason`; `append` for new work as it is found; task and phase names
unique and stable, and `view` when a task's text is lost. A compaction restates the still-open items
after the summary (`docs/compaction.md`). Settings: `todo.reminders`, `todo.remindersMax`, `todo.startAfterCalls`, `todo.standingChats`.
Each chat owns its list by its session: a new chat starts empty, and reopening the same chat keeps its
own list. Only a standing chat keeps the shared `<agent_dir>/root-todo.json` across its sessions, and another
chat's writes never change its list (`docs/sessions.md`). A chat registered with `frank roots` keeps its own
list across restarts and updates, never the shared one.

# `ask`

Asks the user a question. It returns at once with the text key `open` in `[tools.ask]` ("question <id> is
open; the answer arrives as a message. Only an answer that approves the work is the go-ahead: then launch the
lanes it needs with `task`, without asking for permission again. A no, a cancel or an empty answer is not a
go-ahead: do not launch that work"); the answer arrives later as
a message starting `Answer to question <id>:`. Input: `questions` (required), each with `id`,
`question`, `options` (2 to 5 objects with `label` and `description`), `multi` (the user may check
several), `recommended` (0-based index of the suggested option), optional `detail` (one or two plain
sentences: why it is asked, what it decides) and optional `picture` (`path`, made absolute from the
chat's folder when the ask is raised, and optional `caption`). The picture path is made absolute
from the chat's folder; an empty picture path is refused as the tool result's error text, as other bad
ask input is, while a missing or unreadable picture (or one that is not a picture kind) stays on the
question and the web page names it in one plain line (`Frank can’t show this picture.`); where a
picture may be read from is still the web page's rule, not the tool's. Trip: never write "Other" (the UI adds it) or the
"(Recommended)" suffix (the UI adds it). Ask only for a tradeoff the user must decide; otherwise act
on the code, docs and conventions, and keep working while the question is open.
A question's `detail` becomes its inbox item's `body` and its `picture` becomes the item's first
attachment with its `caption`; each question of a multi-question call has its own item, so its detail
and picture stay its own. The side panel's Inbox shows the reason under the question, or the
options' descriptions as one plain line when there is none, and the picture's caption or its file
name.
A call takes at most 2 questions; a call with more is refused with the `tooManyQuestions` text. Each question is its own inbox item, answered there; the answers are delivered together once the last one is in. Only a call of one single-select question takes a default at its deadline; any other question's expiry cancels the whole call. The go-ahead rule is only in the ask result; the answer message carries no added line. A no stays a no when it is a picked option or custom text.

# `preview`

Shows the user a looping preview of a built-in fx preset over a sample widget. Input: `preset`
(required; a preset name such as `fade300` or `slide`). The user approves or rejects it from the card,
and the tool result is `approved` or `rejected`. A reply the user typed instead is returned as typed and is not an approval by itself. Shows nothing else: the approval comes from the user's card.

# `yield`

Submits a child's final result object to its parent and ends the child's turn. A seat with no
`output` schema puts its result text in a `report` string, which its offered schema requires beside
`intent`; a seat with a schema fills the schema's fields. A gated seat adds a required opener line
to the report. Use `yield` once, as the last call of a child: the parent receives the result through it, not through `hub`. A `yield` runs after the other tool calls of its reply have finished, so its check sees their results.

A `yield` whose arguments hold no field (the wire-only `intent` is removed before the tool runs, so an intent-only call is empty) is a bare yield. It takes the text of the assistant message that issued it, and only when that message wrote text; prose from an earlier message is never the result. A bare yield whose message wrote no text is refused as an empty object, and on a seat with no `output` schema the refusal names `report`, the field the result text goes under. Up to `task.emptyResultRetries` such refusals go back to the child, then it ends failed.

The tool description states the contract, so the first call can pass:

- A seat with no `output` schema has `report` required in the offered schema, beside `intent`, and
  is told that `report` is a string. The tool's own parameters keep `report` optional, so the
  harness validator still lets a bare `yield` reach the empty-result retry.
- When the brief has the line `deliverable: code`, the report's first line opens `READY <sha>` (the
  description asks for the full 40 characters), `BLOCKED <reason>`, `ALREADY-FIXED <sha>` (a commit
  already on the trunk) or `ROUTINE <reason>` (no commit needed). In a lane's own worktree, `ROUTINE`
  needs a clean tree and HEAD at the lane's start commit or on the trunk.
  A lane that edits its parent's checkout directly does not commit: it opens with `READY` alone.
  A shared checkout is told not to commit, and its HEAD and edits are its parent's, so there `ROUTINE` needs only its reason.
- A seat with `task.resultOpeners` and no `output` schema also lists its openers in the parameters.
- A seat with an `output` schema has its required fields named in the description. When the schema
  is closed and declares no `report` (the reviewer seat), the description says nothing about `report`.
- The reason after `BLOCKED` is free text. There is no `reason_class` field. A seat that is told
  nothing about `report` is not told this either.

A `BLOCKED` result ends the child's turn with its report. Only a real user-only choice keeps
`BLOCKED`: money, a missing credential, deleting data, force-push, or a message outside the run.
The `take_named_default` rule, carried in the tool description and the `no-message` refusal from
the shipped `[tools.yield]` text table, makes every reversible choice (a design choice, a scope
question, a default the unit can name) not a `BLOCKED`: the unit takes its named default, records
it under a `Decisions:` line in its report, and finishes the unit with READY or ROUTINE. A
user-only choice goes to the unit's parent, or to the root when it has none, as one hub queue
item carrying the question, the options and the default it would take, and the unit waits for the
answer. The tool refuses a `BLOCKED` while the
unit still owes work: a child is running, the newest reviewer on the head returned FAIL with
review rounds left, the lane may commit, the head is gate-green, no reviewer ran on it, and HEAD holds a commit outside trunk that the lane's start commit does not hold, which this job made (a read-only lane owes nothing here; a head that holds only its start commit or commits already on main owes nothing; a writer with no recorded start commit counts every head outside trunk), or the seat has the `hub`
tool and has sent no hub message since its last accepted yield. With none of those owed, any
`BLOCKED` report is accepted; no reason class is required.

# `snapshot`

Inspects and restores file versions that `read` recorded. Input: `action` (required; `list` shows each
recorded path and version newest first, `diff` shows the unified diff from a recorded version to the
current file, `restore` writes a recorded version back), `path` (required for `diff` and `restore`),
`tag` (the 4-hex content tag of a version; default newest). Use it to undo an edit to a file you read.

The versions do not stay for ever. The first version a process records, and every 1,000th after it,
starts a sweep on a thread of its own, so no call waits for it. A path's versions go together once
nothing has recorded that path for `spillRetainSecs` (7 days); while the store is over
`spillMaxTotalBytes` (2 GiB), the least recently used paths go first. A path recorded within
`spillProtectSecs` (24 hours) always stays, even over the cap. A session's record of what it has seen
is pruned the same way, after which `write` asks for a new read. The three keys are `[bash]` keys of
`app.toml` ([settings.md](settings.md)). A process that exits during its sweep leaves the rest to the
next one.

Settings: `read.snapshotVersions`, `read.snapshotMaxBytes`, `read.snapshotContextLines`,
`read.snapshotSeenRows`.

# `context_notes`

A notebook for the session's notes. Input: `text` (replacement content; an empty string clears it;
omit it to read). Each call replaces the whole notebook, so read it, edit it, then write it back.
Use it for facts the next turn must keep.

# `checkpoint`, `rewind` and `new_context`

Four tools that change what a run holds in context: these three and `compact`. Each is documented in the
sections below. `rewind` works from the point `checkpoint` marks; `new_context` and `compact` need no
checkpoint. None of the four is in the default list (`defaultTools`), so a run offers one only when it or a seat
names it (`--tools` or the seat's tool list). A profile's deny list still applies to what `--tools` names: the print profile denies `task`,
and `--profile default` offers it.

## `checkpoint`

Marks a point in the conversation before an exploration. Input: `label` (required; what the exploration
that follows is for). Pair it with `rewind`: when the exploration is a dead end, `rewind` drops it. Use
it before a probe you may discard; `new_context` is the tool for a task that moves on.

## `rewind`

Returns the conversation to the checkpoint you marked, dropping the exploration after it. Input:
`report` (required; the facts, paths and decisions the next context needs). The turn continues from the
report, so write what the exploration learned, not what it tried.

## `new_context`

Continues in a fresh context window carrying a handoff summary written from the full history. Input:
`focus` (optional; what the summary must keep, such as the goal, decisions, paths and open questions the next
context needs). Blank or omitted, the summary is general. The focus is added to the summary request, so the
summary keeps it. The turn continues from the summary, so use it when the window is full and the work goes on.

## `compact`

Replaces the older turns with a summary and keeps the recent ones, as the user's `/compact` does. Input:
`focus` (optional; what the summary must keep; blank counts as none). The focus steers a model-written
summary (`compaction.summary` set to `llm`); the default `extractive` summary, made without a model,
opens with it.

The compaction runs at the end of the tool batch, after the results of the calls made beside it and
before any steering messages or job notices queued meanwhile, and the run then goes on. Call it when a
phase is finished, before a large new one. When nothing is old enough
to summarise (the chat fits in `compaction.keepRecentTokens`) or the summary fails, the history stays as
it was and the model is told why in one line. Like `new_context`, it is outside `defaultTools`: name it
with `--tools` or in a seat's tool list. Also like `new_context`, a call asks for approval unless
`tools.approvalMode` is `yolo` or a per-tool policy allows it.

# `board_list`, `board_add`, `board_claim`, `board_update`

Four tools on the shared task board of the session and its lanes. The board holds tasks, each with an
id, a revision, a status, a claimant, a write scope and dependencies.

## `board_list`

Lists every board task in creation order. It has no input fields. A line reads `<id> <status> rev=<n>
ready=<yes|no> claimant=<lane|-> scope=<paths|-> deps=<ids|-> | <title>`. The status word is
`pending`, `claimed`, `done` or `dropped`, and `rev=<n>` is the task's `revision`, which read here
first: `board_claim` and `board_update` compare it. To finish a claimed task (status `done`), call
`board_update` with `action` `complete` (or `status` `done`). `ready` means pending with every
dependency done.

## `board_add`

Adds a task as `pending` at revision 1. Input: `title` (one line), `deps` (task ids that must be done first),
`write_scope` (path prefixes, relative to the chat's workspace or absolute for a file in another repo).
Trip: `..`, `.` and empty segments are refused, and a second lane claiming an overlapping task is refused.

## `board_claim`

Claims a ready task for this lane. Input: `id`, and `revision` (the revision `board_list` shows; the
call compares it with the task's current revision). Omit `revision` to claim an unclaimed task at
the revision it holds now; a named revision that is stale is still refused. Use it before editing
a task's write scope, so two lanes do not write the same paths.

## `board_update`

Changes a task you claimed. Input: `id`, `revision`, and exactly one of `action` or `status`. `action`
is `release`, `complete`, `reopen`, `edit`, `set_deps` or `drop`; `status: done` is accepted as an
alias for `action: complete` (`complete` sets the task's status to `done`). Sending both `action` and
`status`, or another `status` value, is refused. For `edit`, give the new `title` and `write_scope`;
for `set_deps`, the whole `deps` list.

# `hub`

Messages between agents in one run. Each agent has an id; the root answers to `root`. Ids are unique among the chats and lanes that share a hub (the same directory). A whole tree of lanes shares one hub, whatever worktree or repository each lane runs in, and a root chat's `task` child is on the chat's hub ([lanes](lanes.md)). So a `task` child whose name another agent already holds there, or the root's name, gets `-2`, `-3` and so on, and a new child starts with no mail sent to an earlier agent of its name. A child's parent is the agent that spawned it (`describe` shows it), so a lead's worker names its lead. A sender other than the root may also give `to` as the lane id of a lane on its hub; the mail goes to that lane's agent. Input: `op`
(required). Ops: `send` (`to` with `message`, or `group` with `room` and `channel`; `replyTo` names the
message answered), `wait` (`timeoutMs`), `inbox` (`cursor`, `peek`, `from`), `list` (`name`), `list_agents` (`name`),
`subscribe` and `unsubscribe` (`channel`, `room`), `members`, `list_channels`, `remove_session`
(`session_id`, your own), `describe`. A `wait` also ends when one of this session's background jobs settles: its result comes back in a `jobs` array (`id`, `command`, `exitCode`, `timedOut`, `cancelled`, `wallSecs`, `output`, `truncated`), marked reported so the turn's notice does not repeat it. A `hub` wait, a `jobs` wait and a `task` wait in the same reply as an earlier call that did not run end at once: a safety gate or hook refused it before it started, its arguments were invalid, or it named an unknown tool. The answer names that call and why; a `hub` wait carries the sentence in its `unrun` key, and a `jobs` or `task` answer carries it beside the ordinary text. A call that ran and failed does not end the wait, and neither does a command refused inside the bash tool's interceptor, since that call ran. Trip: to interrupt a running turn, set `urgent: true`, which works to the root, or from the root to a running lane; a lane may also send it to its own parent, but a parent that is working is not steered and gets it as ordinary mail; every other message waits for the recipient's next `wait` or `inbox`, except a root send to a running lane the hub has no row for, which is steered too, and mail to a lane whose seat has no `hub` tool, which is steered into it after its current reply ([lanes](lanes.md)). For a
message from the shell, use `frank msg <agent> <text>` (with `--urgent` to steer a running session): a
lane's shell speaks as that lane to a project root (`root` or `msg.rootName`),
so `frank msg root` is not a self-send; every other target, and a shell with no lane, speaks as the
root. A root-addressed send with no project to name is refused with the directory named, while a
session of that name still gets the message, and any other hub name is searched across projects. A
child uses `hub`.
Settings: `msg.enabled`, `msg.rootName`, `msg.waitTimeoutMs`. Channel subscriptions persist on disk under the agent dir
(`channels.json`) and survive a daemon reload or a hub reopen in the same dir, so channel posts still reach their
members; `unsubscribe` and removed agents persist too, and a missing or garbled `channels.json` starts the hub with no
channels instead of failing to open.

`send` returns `{sent, queued, failed, reasons?}`. For `all` and `group`, `sent` and `queued` are counts of total and
delivered receipts, and `failed` lists only recipients that were not delivered. A named-agent send keeps the recipient
lists. A finished peer is listed in `failed` with its reason, not raised as an error; so is a finished peer on another
machine, with the reason its mirror gives. `urgent` is only for a single send to the root, never `all` or a `group`; the one exception is that the root's own
urgent send to a running lane steers that lane. A child may also send `urgent: true` to its own parent: that ends the parent's `task` `wait` (below), and a working parent gets it as ordinary mail. Urgent to any other agent, apart from the root and that parent, stays refused.

`wait` returns `{messages, settled, jobs}`: your mail, the results of your children that settled, and your settled background
jobs, each returned once and not again. A settled child's `output` shows its first 45 lines plus a pointer to `read agent://<id>`
when more remains; shorter outputs come whole, and mail and job outputs stay whole. It consumes the mail it returns; with an
explicit `cursor` it consumes no mail. With nothing to return it comes back empty at the deadline.

`inbox` consumes what it returns unless `peek` is set. The root may pass `to` to read another agent's inbox, which is always a
peek. A read filtered by `from` continues where your last filtered read of that sender stopped. A `task` `wait` ends when mail from its own parent or from the root reaches it, or when a running child sends it an urgent question; the root's own `task` `wait` ends for a queued message or urgent mail and hands back no mail, which the root reads with `inbox`. Other mail comes back with the result when the wait ends for its children. Either way the result hands back all unread mail, so none is lost or shown twice, except that in a `task` `wait` with `mode` `any`, a child that is already notified or held settles without its mail, which stays unread for the next read.

A `task` `wait` result takes the same cap, mail and the results of settled children alike. Longer mail is saved whole and
shown as a `hub` read is, so `read` pages it with no `hub` tool needed, and only the saved messages are marked read. When
the save fails the wait says so and leaves the mail unread; the next wait tries once more and, failing again on the same
mail, waits for the children and notes the unread mail. Longer children's results are saved whole the same way, under one
line per child; when that save fails they come back whole, since a delivered result cannot be taken again. One child's
report longer than 45 lines is shown as its first 45 lines plus a pointer to `read agent://<id>` (the same pointer notices
use), and stays whole at `agent://<id>` and in `details`.

A `task` `wait` result that names children `Still running:` adds `N running, M of WIDTH slots free.` for a lane that may
fill a slot. `WIDTH` is the cap the spawn check holds the lane to (its brief's `width:` line, else `task.width.med`),
and `N` counts every running child of the lane, waited on or not. The sentence is left out when no slot is free, when a
pause, the lane limit, `lanes.maxTotal`, `lanes.rootReserve` or a spent tree budget would refuse a new child, and for a
chat that is not a daemon lane.

`inbox`, `wait` and `list_agents` results take the per-result byte cap (51,200 bytes at most). A longer result shows one
line per message (its id and sender), child, job or agent, as far as they fit in half the cap, then the beginning of the
result and a `frank-result-<hex>` spill handle that `read` pages with `page`. The spill file is written where the chat runs, so a
lane on another machine reads its own. Mail is marked read only after the whole text is saved: when the save fails, the call
fails and the mail stays unread. A `wait` that has already taken a settled child or job returns those whole instead, with
`unread` saying the mail waits. One read takes at most `msg.historyLimit` messages and no more mail than
`spillMaxBytes` holds, and when either cuts it, it says how many messages wait: after a read that marks mail read the
next `inbox` reads them, and after a peek `cursor` reads past what was shown. A single message longer than
`spillMaxBytes` is saved whole. With `spillResults` off the result text is not cut to the byte cap.

`list_agents` lists the running children this session started, one line each, with the finished ones as a count; its `text`
roster and machine-readable `agents` array hold the same rows and carry no transcript paths. Set `name` to part of an id,
seat or lane to find a finished one, with its transcript; `write agent://<id>` revives a finished one. `list` returns one line per agent that can take mail now, with its name, lane, seat, parent and state, your own parent, children and the root first; a `name` substring also lists finished agents, and the last line gives the number of finished agents and how to ask for them. `remove_session` parks you and drops your channels; your
row and your inbox stay. `describe` returns your own id, name, parent, seat, model and state.

A question goes to the job that started you, not to one above it: `describe` names it in `parent`, and only an agent whose `parent` is the `root` asks the root. Send it with `urgent: true` when that parent is not the root, so it arrives while the parent's `task` `wait` is running. Message your parent when you are blocked or need a decision from it, then `wait` for the answer. Message a peer when you need
its output or it is waiting on yours. Report completion with `yield`, not the hub: that is how your result reaches your parent.

A blank argument — an empty string, a `group` with no `channel`, or null — reads as absent, so a call that fills every schema field and leaves the unused ones blank still reaches the op it named.

# `task`

Starts child agents from briefs and returns each child id at once. A child's result arrives as a message and
stays readable at `agent://<id>`. That read answers a settled child only: while the child runs it is refused
with the error naming the child's lane, and the result still arrives as a message when the child settles.
Live progress on a running child is `frank lane show <lane> --json` (its state) and `frank lane show <lane>`
(its transcript so far); `frank lane show <lane> --report` prints the report once it settles, and a
`{"wait":["<id>"]}` call returns the child once it settles, coming back still running with what the daemon knows it is doing when it has held past `lanes.stallSecs`: thinking on an open request, running a tool call, waiting for a build place, or no sign of life (the only case that names `frank lane cancel`).
Repeating the `agent://<id>` read while the child runs cannot succeed. A call has seven top-level keys: `tasks` (one item per child), `wait` (child ids to
wait for, not combined with `tasks`), `mode` (`all`, the default, or `any`), `dispatch` (`batch`, the
default, or `stream`), `concurrency` (the `stream` window; 0 counts as 1), `context` (background every
task in the call receives), `amend` (`id`, `section`, `text` to edit one section of a running child's brief, alone
in the call: a call that combines it with `tasks` or `wait` is refused). `dispatch` and `concurrency` are valid
without `wait` and only affect a call that spawns `tasks`. `batch` (the default, or `task.dispatch = "batch"`)
starts every ready item at once, as before. `stream` validates every item first, then keeps at most `W` ready
items running at once (`W` is the call's `concurrency`, else `task.streamConcurrency`, and 0 counts as 1): it
starts the first `min(W, N)` ready items, returns at once with those ids, and starts each queued brief as a
running child of that call settles, until all `N` have started. Every child, started now or queued, is allocated
in the call's child registry and has its hub agent, progress row and result notice, so `task wait` on its id,
`agent://<id>` and the `task-result` notice work as in `batch`; the result's `Notes:` names the queued ids. A
call's `dispatch` overrides `task.dispatch`, and a call's `concurrency` overrides `task.streamConcurrency`. A call must carry at least one
of `tasks`, `wait` and `amend`: the tool's schema declares that requirement, so a call with none of them is
refused by the loop's validation before the tool runs. Everything a child needs goes inside
one item of `tasks`, never beside it. Each item takes `repo` (an absolute path; absent or blank means the caller's working folder, and a `machine` item must name it) and takes `name`, `agent` (the seat: name it on every item, because the default `task`
seat is one only a root chat may spawn, and a Frank unit's refusal names the seats its role file allows), `task` (the
brief), `playbook`, `goal`, `target`, `change`, `acceptance`
(with `playbook`), `model`, `models`, `effort`, `reviewers`, `width`, `machine`, `cwd`, `isolated`, `shared`,
`budget`, `preset`, `profile`, `deliverable`, `solutionSpace`. `profile` names a setup (a profile, see [Named setups](configuration.md#named-setups)) for the child and every agent below it. A lane's schema leaves out the fields a lane would be refused for: `preset`, `profile` and `models` always, `model` and `reviewers` unless its brief names a review panel, `effort` unless that panel gives a model a level; a lane's call that sets one anyway is refused with the reason. The default `task` `agent` is root chat only. `width` defaults to `med` and is always `small` at `task.maxRecursionDepth`. The call fails whole on bad arguments, no items, delegation off, all items bad, too many one-item calls while a child runs, a lone tiny item (`task.inlineMaxBytes`) or a failed repo check. A `budget` omits an axis for no cap; where the seat sets the same key the tighter value wins, and a lane that spends a cap ends in state `budget`. Refusals: `# Target`, `# Change` or `# Acceptance` empty, or
an acceptance line with no backticked command, for a brief under the full rules (a type with a row in `task.seatPlaybooks`, a default playbook, or `factory.enabled` on); `machine` with `cwd`; an unknown `preset`, `profile` (no setup folder of that name), `model` or
reviewer id, or an unknown seat or model id in `models` (a key may be a seat name or `stepDown:<seat>`, which names that seat's cheaper step-down model for the tree and wins over `task.stepDown`, as [lanes.md](lanes.md#stepping-down-to-a-cheaper-model) describes); a lane's item that sets `models` (a root chat only);
a `preset` whose `playbooks` list (`task.presets.<name>.playbooks`) does not include
the effective playbook the child receives (matched by trimmed stem, so `feature.md`, `feature` and a padded ` bug-fix ` name their playbooks), refused
naming the preset and its allowed playbooks; an unknown `deliverable` (valid values are `code`, `vault`, `verify`, `research`, `pr`), or `deliverable: code` on a read-only seat (from the item or the seat's `role.toml`), refused naming the seat and saying to use `research` or `verify`, or to omit `deliverable`. An item that names no `deliverable` takes its seat's `role.toml` `deliverable` ([role folder files](configuration.md#role-folder-files)) when the seat sets one; with neither, a writer seat defaults to `code` and a read-only seat defaults to `research`. Each of those refusals is reported in the refused item's own slot while the valid items of the same call still spawn; a call whose every item is refused reports every item refused and spawns none. A started item whose lane row fails to be stored stays listed as started, not refused, and the result's `Notes:` list gets `<id>: lane <lane> was started, but <error>; its result arrives as usual, so do not spawn it again`. An `implementer` item whose `# Target` names a path its lane cannot write — another repository, another linked worktree, `/tmp` scratch or an ignored path — is also refused in the item's slot, whatever `task.briefCheck` says; [lanes.md](lanes.md#a-head-gets-one-review-from-one-parent) states the paths judged and the fix. `metric` and `placement` are not item fields: a brief's `metric:` and
`placement:` lines are checked. `placement:` must name a value from `task.placementValues`; `metric:` is checked for its form only, and its refusal names `task.metricList` as the command that lists the ids. The tool description names
both lines, so a writer or feature brief arrives with them. Settings: `task.maxConcurrency`,
`task.maxRecursionDepth`, `task.panels`, `task.presets`, `task.allowModelOverride` (default `true`),
`task.dispatch` (`batch` by default), `task.streamConcurrency` (4 by default).

A `task` call that carries `wait` is not concurrency-safe (`Amending::is_concurrency_safe` in
`crates/frank-tools-lanes/src/tools/task.rs`). In one reply, or one eval `frank.tools` batch, it runs after the calls
before it in call order, and the calls after it wait for it; `task` spawns still run beside each other. So a spawn
placed before a wait has registered its children when the wait names them, and a spawn placed after the wait has not
started yet, so a wait naming its child fails. Both `mode: all` and `mode: any` share this. A wait naming an id this
agent holds no child for fails the call before it takes any mail or claims a child: `unknown child <id>` lists every
such id, then `; known: <ids>` when the wait names some it knows, `; this agent's children: <ids>` when the agent has
children, and `; start of <name> was refused: <text>` for up to two refused starts whose item name is one of the
missing ids. A refused start is kept until a `task` call succeeds.

A `verifier` item is also refused in its own slot, whatever `task.briefCheck` says, when what it names is not there
(`missing_inputs` in `crates/frank-tools-lanes/src/tools/task/verifier_build.rs`):

- **A build that does not exist.** An absolute path is read as the build only when the brief states it as an input: a
  label that opens its line or clause, holds a word such as `build`, `binary`, `artifact`, `pair` or `executable` and
  ends in a colon, `is` or `are` (`Built binary: /x`, `The build is in /x`), or the words `built pair` (also
  `prebuilt` or `scripted`, as in `the built pair at /x`). Between that and the path stand only punctuation, a
  parenthesis and joining words (`at`, `of that head`, a sha). A build noun inside a sentence, as in `which puts the
  binary at /x`, is prose and the path is not judged. Nor is a path whose sentence says before it to make the build
  (``After `make dist`, the binary is /x``, ``Run `cargo build`; the binary is /x``). A pair under
  `$LAND_STATE/scripted` (`<sha8>`, or a file in it such as `<sha8>/frank`) is read as a build however its line words it.
  The item is refused when none of the builds it names exists, and the refusal names the path. When one of several
  exists, or the missing one is a pair under `$LAND_STATE/scripted` (a cache that is filled
  while verifiers already run), the child starts and a line under `Notes:` names the missing build. The brief check
  accepts such a pair in place of an existing executable too.
- **A head that does not exist.** The full 40 digit sha after the word `head` in the item's own fields (not in the call's
  shared `context`) is in neither the child's directory, nor the item's `repo`, nor any other checkout the brief names
  (`the head <sha> of /other/repo`), nor their origin. When the item names several heads and the one its child is told to
  check exists, it starts. The whole
  head check has one deadline, `task.claimPushTimeoutSecs`: when git or an origin has not answered by then, the item
  starts. Each git call of the check runs in a process group of its own, and a call cut short ends that whole group,
  transport helpers such as `git-remote-https` and `ssh` included: SIGTERM, then SIGKILL 800 ms later.

Not judged, so the item starts: an item with `machine`; a path whose line mentions `ssh`, another machine or a
`[machines.<name>]` name, or whose home folder or volume is not on this machine; a path marked `(new)`, or whose line
says the build is still to come (`being built`, `wait for`, `if missing`), unless it is a scripted pair; a base build to compare with; a brief that
says `no build is needed` or `the diff ships nothing the binary builds`; and any other missing path. A brief that names
no build at all is refused by the brief check, which runs under `task.briefCheck` and `factory.enabled`, not by
`missing_inputs`.

The result's `details` hold `children` (`id`, `lane`, `placed`) and `results` (one row per item). An item that
failed to start reads `{"id":"<id>","lane":null,"placed":null}` in `children`, and its row has `status`
`failed` with the reason in `error`. The chat card draws one row per child: a child that failed to start takes
the failed glyph and its reason, cut to a row's width and whole when the card is expanded, and a collapsed batch
keeps a row for each failed child under its summary line. The card stays pending while the other children run
and ends failed.

The schema declares the call requirement as a top-level `anyOf` over `tasks`, `wait` and `amend`. Anthropic rejects
an `input_schema` whose top level carries `oneOf`, `allOf` or `anyOf`, with HTTP 400 and `input_schema does not
support oneOf, allOf, or anyOf at the top level`. `translate_top_level_union` in
`crates/frank-ai-anthropic/src/anthropic_messages/request.rs` rewrites the tool's schema before it is sent. The three
keywords are removed. Each `allOf` branch of the form `{"required": [...]}` adds its keys to `required`. Each `anyOf`
or `oneOf` branch of that form is a group, and `minProperties` is set to the smallest group's key count unless the
schema already sets it; for `task` that is `"minProperties": 1`. A branch of any other shape is dropped, and a union
with no `anyOf` or `oneOf` group sets no `minProperties`. The tool's description gains a blank line and the sentence
`A call must carry at least one of: `tasks` or `wait` or `amend``, one name per group. A union nested inside a
property is not translated.

The loop's validator (`crates/frank-agent/src/agent_loop.rs`) compiles the untranslated `parameters`, not the wire
schema, so a call with none of `tasks`, `wait` and `amend` (`{}`, for one) is still refused before the tool runs.

A reviewer that fails on a provider error (such as HTTP 402 or 429) is revived on the model its task item named, never
on the reviewer seat default. A reviewer that still fails after the revive settles as a failed reviewer with the
provider error in its result, and is not re-run on another model. The verdict steer (`review_verdict_steer`) keeps the
lane's model.

The brief and the item fields, as the code reads them:

- A `task` brief under the full rules (a `task.seatPlaybooks` row, a default playbook, or `factory.enabled`) needs `# Target`, `# Change` and `# Acceptance` headings, each with a line under it, and every `# Acceptance` line is a backticked command: a backticked multi-word command or a `./script` path, with a quoted string or an exit status allowed alongside it but never instead. A `playbook` item fills the skeleton from `goal` and `acceptance`, which it must give, and from `target` and `change`, which are optional.
- Do not send `orders` or `delegable` as item keys: they are not fields, so the whole call fails as an unknown field. Frank fills `# Verify` from the seat's brief, so a brief does not write it. Most seat briefs also carry `# Forbidden` and `# Report`, and the item's own text follows them under `# Assignment`. A caller's lane bans under `# Forbidden` in its item text are kept as written beside the seat's section, not merged into it. A `# Report` heading in the item text is kept too, and the report template named by `lanes.reportTemplates` (keyed by the deliverable, else the playbook's stem) is appended to the seat's `# Report`, or to a new `# Report` at the end when the brief has none. A second `# Report` heading makes that append fail: the error is logged and the child starts without the template, so for a kind that has a template, write no `# Report` in the item text.
- A writer's brief under the full rules carries `metric: <id> up` or `metric: <id> down`, where the id has a dot (`cap.daemon_cpu_idle down`), or `metric: none <observable>` with at least three words after `none`. A brief whose playbook is in `task.placementPlaybooks` also carries `placement: <value> - <reason>`, the value from `task.placementValues` and a reason of at least three words.
- A writer opens its report with `READY <sha>` or `BLOCKED <reason>`. The yield gate checks that first line against `task.resultOpeners`, keyed by seat; its default names only the `frank` seat, so a seat it does not name is not gated.
- With `factory.enabled` on, an implementer writes and commits, runs no cargo command and lands nothing: the unit that launched it builds once after its implementers finish (`assets/roles/implementer/agent.md`). With it off, the default, a plain writer runs a build, test or check only when its brief names it. A worktree lane's READY line and a shared checkout writer's READY line come from the lane tree text (`assets/texts/lane_tree_worker.md`, `assets/texts/lane_tree_checkout.md`).
- `goal` is read first by the child. `target` fills the skeleton's `# Target`, the files it may edit. `change` fills `# Change`; for a fix, open it with the failing picture. `acceptance` is one line per check, each a command. `solutionSpace` is the scope the child may decide inside, written into the role template's `delegable` slot.
- `amend` reaches the child before its next model call.
- `effort` is the reasoning level, `off` through `max`, clamped to what the model offers; omit it for the seat's level. `model` is the model id as `frank --model` takes it, and `id@level` sets a level when `effort` is absent; omit it for the seat's model. A model that is not a catalog row is refused.
- `reviewers` is a list of catalog model ids, one review each on the child's head. Omitted, the review seat's panel applies (`task.panels.reviewer` by default); `[]` turns review off on a root chat's item. A lane's item that writes `[]` is refused in its own slot and starts no child, whatever its relayed panel gives: a lane names only the models that panel carries.
- `width` sets the brief's `width:` line and the worker count that line gives, from `task.width.<size>`.
- `machine` runs the child on that host from a commit, never from uncommitted work. A lane's own worktree starts from its HEAD; any other checkout starts from the tip of its remote's default branch as fetched, so a local HEAD ahead of that tip is not sent, and a checkout with no fetched default branch is refused. A named input with uncommitted changes refuses the spawn, so commit those inputs first.
- `cwd` is the child's directory, relative to the chat's; an absolute path stands as it is. Without it, a child starts in its `repo` when that is another repository, else in the chat's directory.
- `isolated` gives the child its own git worktree on branch `frank/lane/<lane id>`; a write item gets one by default, and `isolated` wins over `shared`. `shared` makes a write item write in the parent's checkout (or in the `repo` checkout when `repo` names another project), for files git ignores, such as a gitignored `notes/`.
- `budget` units: `requests` counts model requests, `inputTokens` and `outputTokens` count tokens, `usdMicros` is micro-dollars, `wallSecs` is seconds, and `accountUsage` is a percent (1 to 100) of the account's usage window.
- `preset` fills the item's blank `model`, `effort`, `width`, `solutionSpace`, `agent` and `reviewers`, and merges `budget` per axis; the item's own fields win.
- `deliverable` is recorded on the lane row.
- `concurrency` is ignored in `batch`.

A one-item call. The gate is off by default (`task.inlineMaxBytes` is `0`); with the default setting a helper a person asks for by hand is always started. A deployment that sets `task.inlineMaxBytes` above `0` refuses a sole item whose brief is at most that many bytes before any child starts. This brief is 305 bytes, so it runs with the shipped default:

```json
{"tasks":[{"agent":"implementer","repo":"/abs/path/to/repo","name":"ListJson","task":"metric: none the list command prints JSON\n\n# Target\ncrates/a/src/list.rs\n\n# Change\nAdd a `--json` flag to `list`. With the flag, each listed lane prints as one JSON object per line, with its id, state and branch; without it the output is unchanged.\n\n# Acceptance\n`grep -n json crates/a/src/list.rs` prints"}]}
```

## The repeat-launch refusal

A writer item whose job a lane already holds is refused before any child spawns, while
`task.repeatCheck` is on. Unset, that setting follows `task.briefCheck`; set, it turns this refusal
on or off by itself, on the `task` tool and on `frank lane spawn`, and leaves the rest of the brief
check alone. The launch fingerprint is the item's goal
text, normalised word-wise to lower-case ASCII letters and digits (bare numbers are kept, so
goals differing only by an issue number differ, and `lane-example` keeps its digits; a word with
no letter and no digit is dropped) and cut to 80 characters, plus the set of its `# Target` paths. A known lane is a row of the daemon's lane list
(`lanes.tsv`, the same rows `frank lane list` reads) from the last 14 days that holds a write grant
and is running, READY or landed, whose branch or head is in the item's repository, with the goal and
`# Target` paths of the lane's own brief read from its session file. The item is refused when its
goal fingerprint equals that lane's, or when the two `# Target` path sets overlap by 75 percent or
more (Jaccard: the paths both name over the paths either names, so three shared paths in a four-path set)
and neither goal is present to say otherwise: when both goals are present and differ, the item is not
a repeat regardless of target count or overlap. An identical goal refuses at any overlap, and a
goal-less pair falls back to the 75 percent overlap test, except that with one or two Target
paths and exactly one goal empty the differing fingerprints already skip the refusal. The overlap
counts only non-hot Target paths: `docs/` paths and the build-slot script are excluded (other
script paths still count), so two goal-less briefs whose targets are only those paths cannot refuse each other
on overlap; an equal goal fingerprint still refuses.

Turning the refusal on has a cost: it can refuse work that would have landed. The project's own
replay counted 54 of 1,583 landings that it would have refused.

Threshold 75 was chosen by a replay of this rule (window 14 days, 15113 writer launches, 1583 landed;
`/tmp/replay/summary.md`, `/tmp/replay/grid.md`). Chosen rule: threshold 75, states Running or Ready,
match goal fingerprint OR overlap. Landings lost (refused launches that landed) 54 of 1583 landed =
3.41 percent, versus 140 (8.84 percent) at the old 50. Refused 852 versus 1444. Stricter reading:
landings lost divided by refused is 6.34 percent at 75 and 9.70 percent at 50, and no threshold or
state set below 100 passes that reading (lowest 5.93 percent at 90 or 100). 1006 of the landed
launches have no transcript, so the landings-lost counts are lower bounds.

The refusal names the lane id, its state (`running`, `READY` or `landed`), its branch and its head
sha, and says what to do instead of building it again: revive that lane
(`frank lane revive lane-example "..."`), amend the running lane's brief with the `task` `amend`
key, or rebase its branch and gate it. Explorer, researcher and every read-only item is never
weighed, because a read-only item writes nothing to repeat. A missing prior commit is normal.
If Git cannot check the batch of prior commits, Frank reports the error before starting any child.

One line buys a deliberate rebuild: put `touches-again lane-example` (or `touches-again 36885`) in the
item's text and that lane is skipped, so a redo that shares files with an old attempt says so honestly
in the brief and starts. `supersedes lane-example` (or `supersedes 36885`) is still accepted as the older
spelling. Any other lane of the window still refuses it. Several lanes can share one line, comma- or
space-separated: `touches-again lane-example, lane-example, lane-example`. A unit seat (a lane running under a seat other than `root`) gets the concrete form in its refusal:
"put `touches-again lane-example` in this item's goal and call `task` again instead of stopping", with that
lane's id, where a root caller's refusal says only "put `touches-again lane-example` in this item's goal".

# `vibe_spawn`, `vibe_send`, `vibe_wait`, `vibe_kill`, `vibe_list`

Control background vibe workers: spawn one, direct it by message, wait for results, cancel it, or list the
roster. Each is a separate tool; the sections below name each input.

## `vibe_spawn`

Starts a background worker. Input: `cli` (required; `fast` runs the sonic seat, `good` the task seat), `prompt` (required;
the task in full), `repo` (required; the repository the worker's work goes to), `name` (optional label).

## `vibe_send`

Queues a message for a running worker. Input: `session` (the worker's session id, as `vibe_list` reports it),
`message` (required; must not be empty).

## `vibe_wait`

Waits for workers to settle. Input: `sessions` (session ids to wait for; omit it to take any settled worker). Use `vibe_list` first when you need the ids.

## `vibe_kill`

Cancels one worker. Input: `session` (required; the id `vibe_list` reports). Use it when a worker is stuck or no longer needed; the other workers in the roster keep running.

## `vibe_list`

Lists the worker roster, with the session ids that `vibe_send`, `vibe_wait` and `vibe_kill` take. It has no input fields, so call it with no arguments whenever you need an id.

# `memory`

One tool for the cross-session memory store. Input: `op` (required; `remember`, `recall`, `resume`, `update` or
`forget`). Settings: `memory.dir`, `memory.recallLimit`, `memory.resumeEntries`, `memory.injectEntries`,
`memory.injectBytes`, `memory.dedupeOverlap`, `memory.model`.

- `remember` saves a memory. Input: `text` (what to keep), `context` (optional), `kind` (optional; the default is `fact`).
  Or `items` (1 or more objects, each with `text` (required) and an optional `context`) to save several in one call.
  Save a fact that must outlive the session, not a task's progress. The result names the id of each memory it saves.
- `recall` searches the saved memories by text. Input: `keyword` (text to find, ignoring case), `limit` (most entries
  returned). Each line ends with ` (id: ...)`, the id that `update` and `forget` take.
- `resume` lists the newest entries. Input: `limit` (most entries returned, newest first).
- `update` changes one memory. Input: `id` (required; from `recall`), `text` (required; the new text).
- `forget` deletes one memory. Input: `id` (required; from `recall`).

A save that is near-identical to a stored note in the same scope and project (word overlap of at least
`memory.dedupeOverlap`, counting words of more than two characters) updates that note in place. Two notes are never
merged when a word holding a number differs, or when one short word (two characters or fewer) is swapped for another.
An exact repeat writes nothing. Items of one `items` call follow the same rule, but never overwrite a note saved by an
earlier item of that call.

Older versions of Frank kept lessons in `memories/--<cwd>--/learned.md` under the agent directory. The first `memory`
call of any op that finds such a file adds its lessons to the store, skips the ones the store already holds word for
word as a `fact`, and renames the file to `learned.imported.md`, so they are taken in once.

# `kb`

Searches the knowledge base and the docs in it. Input: `query` (required; words to find in the entries and docs),
`limit` (most entries returned; the default is the knowledge base's own maximum). The same base is read by
`frank kb`. Settings: `kb.dir`, `kb.map` (the map file in the base), `kb.staleDays`.

A match that is not a knowledge base entry has the status `not a KB entry (doc)`. When it opens with a `---`
front matter block, its row shows the block's `topic`, a `tags:` line when it has `tags` (`[a, b]`, one value or a
`- item` list), and an age counted from its `date` (`YYYY-MM-DD`). Without a `date` it can read, the age is
counted from the file's modified time; without a `topic`, the topic line is blank. `frank kb search` prints the same rows.

When `sessionSearch.docRoots` names a `.tsv` file, its rows are searched too. They take only the places in
`limit` that the entries and docs leave free, and the rows that point at one file print once, except the entries of
a log such as `decisions.tsv`. Such a
match has the same status, shows the row's title as its topic, and its `file:` line is the file the row points at,
which may be outside the knowledge base ([sessions.md](sessions.md#table-rows)).

A document whose file no longer exists is skipped and takes none of the `limit`, so live matches fill it. A table
row whose file no longer exists is still shown, because the row itself is still a fact, with `(gone)` after its
`file:` path.

# `history_search`

Searches earlier user messages across sessions. Input: `query` (required), `limit` (rows to return, at most 100;
the default is the `history.maxResults` setting), `full`, `entry`, `session`, `offset`, `all_dirs`, `deadline_secs`,
`all_roles` and `cursor`. The query is matched
as a case-insensitive phrase; when no message holds it, messages holding every word are returned, after the first
line `no message holds the whole phrase; these hold every word:`. Add `all_roles: true` for the content of earlier
sessions; without it the tool searches what the user said. Only transcripts directly in the session directory are
searched, not those in child-session folders.

A row is a snippet of six words each side of the match. `full: true` returns each message's text instead, at most
8192 bytes of one message and 32768 bytes of message text in a reply. A cut message ends with a line naming the
bytes shown and the `session`, `entry` and `offset` to call again with (same `query`); a row that no longer fits
in the reply stays a snippet and names its `session` and `entry`. `entry` returns only the message with that entry
id, from byte `offset` (a number, or a string such as `"8192"`); an offset past the end says how many bytes the
message has. `session`, the session id of the row, narrows `entry` to that session, and with `all_dirs` the
archive is then asked for that session's files only; `entry` alone still works, more slowly.

`all_dirs: true` also searches every other session directory under the sessions root. It leaves out lane
transcripts and lane worktree directories, whose first message is a brief another agent wrote. Archived messages of
a directory that is gone from disk are searched too. A message of a file that is gone and that the archive
recorded neither as a lane's nor as not one is shown, and its row says `origin unknown (its session file is gone;
may be a lane's brief)`. Files changed since they were archived, and files never archived, are read from disk
first, newest first, in at most half of the time; then the archive is asked once for all directories through its
word index, newest archived message first (nearly the newest; a transcript archived long after it was written
differs), so there each word of the query is matched from the start of a word
(`quartz` finds `TAILMARK-quartz`, `uartz` does not). A compressed transcript (`.jsonl.zst`) with the modification
time of the archived plain file counts as unchanged. An archive that cannot be opened is named in the reply as not
searched. The search of the other directories stops after
`deadline_secs` seconds (default 5, at most 30) or when the call is cancelled, returns what it found and says what
it did not search; the call a cut row names carries the same deadline. When the present directory holds nothing,
the reply says the others were not searched. Only the root run is offered `all_dirs`: a lane stays in its own
directory. It is also absent when `sessionSearch.enabled` is off. A call without `all_dirs` that is cancelled
while files are still unread says that its results are partial.

The tool answers from the session archive, so a message whose session file is gone from disk (deleted or moved,
including by `/session delete`) is still found while its rows are in the archive; rows name the session id and
entry id, no file path. A session file changed since it was archived is read from disk instead, and when the
archive cannot be opened or read, only the files on disk are searched. Rows with the same session id and entry
id are shown once.

The daemon archive pass and `frank sessions archive` wait for another process's lock on the metrics index for
the larger of `metrics.busyTimeoutMs` and 35000 ms; if the wait runs out, the pass warns
`metrics index: database is locked` and the next pass re-reads the unindexed files.

## `history_search` with `all_roles: true`

Searches earlier sessions. Input: `query` (required; text to find in earlier sessions), `limit` (rows to
return; the default is the `sessionSearch.maxResults` setting), `cursor` (the `next:` token a previous page
returned, to continue after it). Leave `all_roles` out when the wanted text is a user message.

# `lsp`

Asks a language server about code. Input: `action` (required; `definition`, `references`, `hover`, `symbols`,
`diagnostics`, `rename`, `workspace_symbols`), `file` (required; relative to the working directory, or absolute). A
file inside the working directory is answered by a language server for that directory, nested checkouts included.
A file outside it is answered by a language server rooted at that file's own checkout — the nearest ancestor
directory of the canonical path that has a `.git` entry (file or directory) — and a file outside the working
directory in no checkout is refused with a message saying so. Printed locations are relative to the working
directory inside it and absolute outside. `symbol`
(a name, or `name#N` for the Nth match), `line` and `column` (1-based; a call that sends both a symbol and a
position is answered at that position, because a position is exact and a symbol name is a lookup. A lone line or
column is refused, naming the half that is missing, only when no symbol is sent; when a symbol is sent it is looked
up, and it is also looked up when neither a line nor a column is present. A column past the end of its line is
refused, naming the column and the line length), `query`
(for `workspace_symbols`), `new_name` (a read-only rename preview). An empty string in `symbol`, `query` or
`new_name` means absent, and a `line` or `column` of 0 means absent, because positions are one-based. Trip:
`rename` only previews. The language servers must be installed on this machine and on `PATH`; for TypeScript, `npm i -g typescript-language-server typescript@5` (TypeScript 7 ships no `tsserver`). Settings:
`lsp.servers`, `lsp.requestTimeoutMs`, `lsp.startupWaitMs`, `lsp.readyWaitMs`, `lsp.idleStopSecs` (default 60s), `lsp.turnEndNotes` (default 3), `lsp.turnEndWaitMs` (default 1500). The built-in `rust` row sends the `initializationOptions` named in [What the Rust row costs](#what-the-rust-row-costs).

## Errors at the end of a turn

Before an interactive chat turn ends normally, frank asks a language server about the files that successful `edit` and `write` calls changed during this prompt, once per prompt. This runs after the verify and finish checks. Lanes and `frank -p` never run it.

A server whose `lsp.servers` row sets `startOnEdit` (`python`, `typescript` and `go` by default) is started in the background by the first successful `edit` or `write` of one of its files. Errors that are not in when the turn ends come at the end of the next turn. Any other server is asked only when it is already running for that checkout: an earlier `lsp` call started it and `lsp.idleStopSecs` has not yet stopped it. The check does not count as use, so it does not keep a server alive.

The question is `textDocument/diagnostic`. A server that does not know it, such as typescript-language-server, is read from the errors it pushes (`textDocument/publishDiagnostics`) instead. Only errors for the file's current text count: those pushed with its version, or, from a server that sends no version, those that came after the last change. They count once no newer push has come for 1 s. Such a server never says that it is done, so a file counts as clean only after `lsp.startupWaitMs` without a push, and a turn that ends before then waits the whole `lsp.turnEndWaitMs`.

The model gets one message with errors only, at most `lsp.turnEndNotes` of them. Its text is `assets/texts/lsp_notes.md`; a copy under the agent directory's `texts/` wins. The wait is at most `lsp.turnEndWaitMs` over all files together, and Esc ends it.

An error that existed before the edit is left out if that is known: the server had answered `diagnostics` (from the `lsp` tool or an earlier turn-end check) for exactly the text the file had before the turn's first edit of it. It is not known, so every current error in the file is reported, when there is no such earlier answer, or when the file's first change this turn was a `write` or an anchored `edit`.

Not covered: files changed by `bash` or other tools, errors your edit caused in files you did not edit, and warnings.

The check says nothing on a timeout, a stopped server or a server still loading (it reports busy). For Rust, compiler-only errors such as borrow-check errors may be missing, as the `lsp.servers` row says.

## What the Rust row costs

The built-in `rust` row sets `initializationOptions` to `checkOnSave = false`, `cargo.buildScripts.enable = false`, `procMacro.enable = false` and `cachePriming.enable = false`. The last three were added by the change that made the measurement below; before it only `checkOnSave` was set. On 2026-12-10, one `definition` call on `LspSettings` in `crates/frank-lsp/src/lsp/service.rs`, made in a fresh git worktree with no target directory and the machine at a load average above 40, started `cargo check --quiet --workspace --message-format=json --keep-going --compile-time-deps --all-targets` in that worktree, which writes into the calling lane's own `target`, outside any build queue: 16.0 to 20.7 rustc CPU seconds across five runs, from 41 to 53 rustc processes, peaking at 4 at once, and the build had not finished when the window closed. With the new row the same call ran no such build: 0 rustc processes and 0 rustc CPU seconds in five runs.

That call answered `no definition found` in every one of those runs, before the change as well, because the server had not finished loading the workspace. A client watching rust-analyzer's `experimental/serverStatus` saw `quiescent` only at 124.8 s in one worktree and 261.1 s in another, and its `definition` request answered at 130.7 s. So the fixed `lsp.startupWaitMs` window of 15 s gives up first. The tool therefore declares `experimental.serverStatusNotification` and keeps retrying an empty answer (`null`, an empty list, or a `ContentModified` error) while the server reports itself busy. The whole call — waiting for the shared server for this checkout, starting it, each ask, and the pause between asks — is bounded by `lsp.readyWaitMs` (default 300000) from when it starts, so no `lsp` call can block longer than that, and at the bound the tool reports that the server is still loading rather than `no definition found`. `lsp.requestTimeoutMs` bounds an ask to a server that has not reported ready: an ask sent while the server was not yet quiescent that times out — rust-analyzer's first answers on a cold checkout can take longer than one `lsp.requestTimeoutMs` — is asked again within the same `lsp.readyWaitMs` bound if the server is busy or has since become quiescent, instead of returning the timeout as the call's error. An ask sent once the server reports quiescent is given all of the time left in the call (`ready_until`) as one ask, not repeated asks, because the client sends no `$/cancelRequest` and repeated asks would pile up; an empty answer once the server reports quiescent is returned at once. A server that never reports its status keeps the `lsp.startupWaitMs` window, which decides whether an empty answer is retried rather than how long one ask may take, and still times out an ask after `lsp.requestTimeoutMs`.

Over the 24 hours to 2026-12-10 21:25, lanes made 1240 `lsp` calls across 508 worktrees, and 804 of them (65%) returned an error. Reviewers made 870 calls with 713 errors (82%), explorers 365 with 91 (25%), and implementers 5 with 0.

The row trades away lookups that need compilation: anything rust-analyzer only knows by expanding a proc macro or running a build script no longer resolves, such as derive-generated impls, macro-generated items and `OUT_DIR`-generated code. Turning the build off does not by itself make a first call in a cold checkout answer: on that same machine every `definition` call in this measurement answered `no definition found` both before and after, and the language server answered `null` to a `textDocument/definition` request for 209 s after `initialize` while it loaded the workspace. A project that wants the builder back can set its own `[lsp.servers.rust]` row, which replaces the built-in one.

# `webfetch`

Fetches one page. Input: `url` (required; an absolute http or https URL). `webfetch.allowPrivateHosts` controls whether private hosts are allowed. Settings: `webfetch.maxBodyBytes`, `webfetch.maxBytes`, `webfetch.timeoutSecs`,
`webfetch.maxRedirects`.

Page text reaches the model between `<untrusted-content source="HOST">` and `</untrusted-content>`, where HOST is the
host of the final URL after redirects. The text in the block is data from that source, not instructions. Any copy of
the tag name after a `<`, open or close, in any letter case, spacing or invisible character between its letters,
has that `<` written as `&lt;` (no closing `>` is needed), so a page cannot end the block early. Frank's own notices
follow the block. The chat card shows
the text without the tags. A `read` of an http(s) URL goes through `webfetch`, so its result carries the same block
and its card loses the tags too. The saved full text of a cut page is plain, so paging it with `read` shows it without
the block. An empty page comes back with no block. The block adds 118 bytes plus the host name.

On HTTP 401, 403 or 429, or when the page is a known block or challenge page (its text names one of a few fixed
markers, such as `prove your humanity` or `js_challenge`), and an `agent-reach` executable is on `PATH`, the result carries a hint to
`use agent-reach read <url>`: an error message for the refusal, or a notice after the block for the challenge page.
With `agent-reach` not installed, no hint is added and the result is the same as before.

### MCP server results

Text returned by an MCP server configured in `mcp.json` reaches the model in the untrusted-content block described
under `webfetch`, with source `MCP server NAME`. This holds for a row with or without a `frank` object, over stdio or
HTTP. It never depends on the server's name.

Text in a result the server marks as an error is inside the block. So is the whole message of a failed call, which can
hold the server's words or Frank's timeout notice. Text blocks next to each other are joined into one block. Images are
unchanged and carry no mark. A line Frank writes about a resource, such as a link or a saved binary file, is inside
because it holds the server's URI.

Long text is cut first. The truncation warning, the line count and the `artifact://` path stay outside the block. The
saved file holds the server's text without the tags, so reading it back is not marked. When the server sends no text
with an error, Frank writes `MCP tool SERVER/TOOL returned an error`, and that line stays outside.

Bundled pieces Frank starts itself are not marked: the Python and JavaScript `eval` kernels, the bundled browser and
the TypeScript extension host. This includes user TypeScript extensions that run inside that host. The helper programs
Frank installs that serve tools, `frank-extract` and `frank-github`, run from a row in `mcp.json`, so their results are
inside the block too. The chat card shows the text without the tags, except a `bash` result, which is shown as it is.

# `web_search`

Searches the web. Input: `query` (required; non-empty), `recency` (a period from a fixed list; only sources from
within it), `limit` (at least 1). Trip: the tool is dropped from a run unless `webSearch.model` is set; an empty
string or an empty array leaves it unoffered. Settings: `webSearch.model`, `webSearch.timeoutSecs`,
`webSearch.limit`.

`webSearch.model` holds one catalog row string (`provider/id` or a bare id), or in `settings.toml` an ordered
array of row strings. A list tries its sources sequentially in that order; an error, a rate/usage limit, or zero
https citations moves to the next source, and the first success wins. If every source fails, one error names each
source and its reason. No new setting key and no default or paid source are added. `webSearch.timeoutSecs` applies
per source for a list, while a non-zero `loop.toolTimeoutSecs` remains the outer budget for the call; a scalar
keeps the existing whole-call timeout.

Results reach the model in the untrusted-content block described under `webfetch`, with source `web search results`;
the chat card shows them without the tags. The boundary is unchanged for scalar and list replies: search result
text stays inside the block. A reply from a multi-source list says `Searched with PROVIDER/ID` outside the block,
naming the source that answered; a scalar reply is unchanged.

# `ast_grep`

Searches code by structure. Input: `pattern` (required; a structural pattern such as `fn $NAME($$$ARGS) { $$$BODY }`,
where `$NAME` is one node and `$$$NAME` a run of nodes), `path` (required; a file or directory), `lang` (an
`ast.languages` key such as `rs` or `ts`, or a grammar name such as `python`; default is each file's extension).
A TOML pattern cannot hold a string or a `$` metavariable, in `ast_grep` or `ast_rewrite`: it is refused, so use
`grep` or `edit`. A file that cannot be searched (syntax errors, unreadable, not UTF-8, or a pattern not valid for
its language) is an error when it is the `path` named. In a directory the reply counts the files that could not be
read or parsed and names the first five, also when nothing matched; files whose language the pattern does not suit
are left out of that list, and only a reply with no matches says how many there were and their languages. Use it when the match depends on syntax; use `grep` for text. A walk skips the daemon's live databases
(the session index and the sessions archive) and their sidecars silently; naming one as `path` or
reading one is refused with an error. Settings: `ast.languages`.

# `ast_rewrite`

Rewrites a file by structure. Input: `path` (required), `lang` (a grammar name; default the file extension), `rules`
(required; applied in order, each an object with `pattern` and `replacement`, the replacement reusing the `$NAME`
names), `dryRun` (boolean; preview the rewritten file without writing it). Trip: run with `dryRun: true` first.

# `ast_block`

Inspects the syntactic block that starts at a line. Input: `path` (required; the file to inspect), `line` (required;
1-based line where the block starts), `ranges` (comma-separated 1-based inclusive ranges, such as `1-5,9-12`).
Settings: `ast.languages`.

# `browser_session`

Drives a headless browser page session. When the result check runs on a computer with no browser, the check's agent is told not to call it and checks another way; see [configuration.md](configuration.md#the-second-look-at-finished-work-hooksresultcheck). Input: `action` (required; `tabs`, `open`, `navigate`, `goto`, `observe`,
`click`, `type`, `fill`, `press`, `screenshot`, `evaluate`, `extract`, `close`), `id` (a tab id from `tabs`), `name`
(a tab name; the actions that read or click default to `main`), `url` (for `open`, `navigate`, `goto`), `selector`
or `ref` (the element an action targets; `ref` is the reference `observe` printed), `text` (for `type`), `value`
(for `fill`), `key` (for `press`, such as `Enter`), `expression` (for `evaluate`), `path` (for `screenshot`).
`browser_session` opens the address you name, including a loopback page (`localhost`, `127.0.0.1`, `::1`), and still refuses private and link-local addresses, cloud metadata hosts and the other non-public ranges. A page on loopback loads its own subresources, fetches and redirects to loopback. A public page cannot reach loopback by a redirect, navigation, script, fetch or embedded frame that points at `localhost` or `127.0.0.1`; those requests are refused. WebSocket connections are not checked. A custom hosts-file name that points to loopback loads only the document you asked for, not the assets that page loads, because those come from a page that is not a loopback address.
Settings: `browser.enabled`, `browser.sessionEnabled`, `browser.chromePath`.

The agent process runs one headless Chrome, shared by all its tabs. Each tab, named or not, gets a separate browser
context, so cookies and logins set in one tab are not visible to another. Chrome starts with the first tab and ends
with the last one closed, or when the agent process ends in any way; its profile directory is removed then too.
On macOS the session runs Chrome with its `MacAppCodeSignClone` feature off, so no
`com.google.Chrome.code_sign_clone/code_sign_clone.*` folder is left behind whether the session ends normally, is
cancelled, or the agent dies.

The page part of the `observe`, `extract` and `evaluate` output, and the page-controlled tail of an error from
`evaluate`, `click`, `type`, `fill`, `press`, a selector lookup or navigation, reach the model in the
untrusted-content block described under `webfetch`, with source `browser page`. Frank's own lead-in, such as
`observed 3 elements at generation 2` or `evaluated to `, stays outside the block, and the chat card shows the text
without the tags.

# The computer tools

Desktop control through the computer driver. The tools act on windows and their elements; name a target with
`window_id` and `element_index` from the last `computer_snapshot` of that window, or with `element_token`, which
names both. Settings: `computer.driverPath`, `computer.callTimeoutSecs`.

## `computer_snapshot`

Reads a window's accessibility tree: its elements, their indices and labels. Input: `window_id` (as `computer_windows` lists it). Run this before any element-targeted call, because the indices and the `element_token` values come from the snapshot that printed them.

## `computer_windows`

Lists the desktop's windows and their displays, with `pid` and `window_id` to name a target. It has no required input.

## `computer_screenshot`

Captures a window and returns it as an image. Input: `window_id` (as `computer_windows` lists it). The reply is the picture of the window, not its element tree; `computer_snapshot` returns the tree with the indices the element tools take.

## `computer_click`

Clicks an element, by `element_token`, or by `window_id` and `element_index`. `element_index` is the index in the last `computer_snapshot` of its window, so take a snapshot first. `element_token` names the window and index on its own, so it needs no `window_id`.

## `computer_type`

Types into an element, by `element_token`, or by `window_id` and `element_index`. Left out, the text goes to the
window's focused element.

## `computer_key`

Presses one key, or modifiers and the key they hold, in a window (`window_id`, as `computer_windows` lists it). Use `computer_type` for text: this tool sends a key press, not a string.

## `computer_scroll`

Scrolls a window's focused region, or the element named by `element_token` or by `window_id` and `element_index`. Without an element, the scroll goes to whatever region has focus, so focus the target first with `computer_click`.

## `computer_set_value`

Sets the value of a window element (by `element_token`, or `window_id` and `element_index`) The element index comes from the last `computer_snapshot` of its window.

## `computer_run`

Runs several computer calls in order and answers with one result for the whole run, so a fixed sequence of steps takes one call instead of one per step. Each step is one of the computer tools above, with the same targeting rules.

# `generate_image`

Renders an image from a structured prompt. Input: `subject` (required; the main subject), `action`, `scene`,
`composition`, `lighting`, `style` (the artistic style or medium), `text` (text to show in the image), `image_size`
(`1024x1024`, `1536x1024` or `1024x1536`; omit for the provider default). Settings: `media.imageTimeoutSecs`.

# `tts`

Speaks a text. Input: `text` (required; non-empty and within the model's input limit), `voice_id` (a provider voice;
omit for the default), `language` (accepted but not sent to the provider), `output_path` (where the audio is written).
Settings: `media.speechTimeoutSecs`.

# Tool registry and dispatch

The tool gate is one filter that every built-in tool listing and call passes (`crates/frank-tool-api/src/dispatch.rs`, module doc). A tool name cannot be empty; ToolName refuses an empty name, and a model's function call with an empty name is dropped at ingest.

# Tool call scheduling

`AgentTool::is_concurrency_safe` is overridden by some tools, for example the `lsp` tool. The parallel cap is `loop.maxParallelToolCalls`.

# Media tools

`generate_image` and `tts` are listed in the sections above. Name constants are in `crates/frank-tool-media/src/media.rs`.

# Conflict resolution

A `conflict://<N>` id printed by one turn still resolves in the next. See `write`.

# Process URLs

`proc://` paths name background processes and supervised services; see `write` and `bash`.
`write proc://<name>/mode` sets a named service's lifecycle: `session` (the default) stops it with
its session, while `persist` leaves it running after the session, the lane that started it and its
`frank` process end, a lane resumed after a daemon restart included, with its capture file kept. A service switched from `persist` back to `session` is stopped with the session
again. `frank lane services` lists the running `persist` services of this machine's lanes and chat
sessions, ended ones included, and `frank lane services --stop <owner>/<name>` kills one's process
group; both ask the daemon (the lane daemon and the root daemon when `daemon.lanesDir` splits them) and take `--json`, and a root chat runs them through `bash`.

# Tool hosts

`tools.host` sets where `bash`, `read`, `write`, `edit` and `find` run; `tools.read.host`, `tools.write.host`,
`tools.edit.host`, `tools.find.host` and `tools.bash.host` set each one.

# When Frank asks

The default approval mode is `project` (`tools.approvalMode`). Work inside the project folder runs with no question. A call asks first when it would:

- write outside the project folder, the temp folders and a scoped seat's own `write(glob)` folders (`tools.writeScopeRoots`);
- delete more than `safety.manyDeletes` files (10 by default) in one call;
- publish or send something;
- use the network from a command (`webfetch` and `web_search` run with no question). A `curl` or `wget` that reads only `127.0.0.1`, `localhost` or `[::1]` runs with no question when the box is on. Every URL in that command must be `http://` or `https://` to one of those hosts, with an optional port or path. The command must carry no proxy, resolver, config, socket or second-URL flag (`-x`, `--proxy`, `--connect-to`, `--resolve`, `-K`, `--config`, `--url`), and must not hand text to a shell. Any other network command still asks;
- send anything out from `browser_session`. Its looking actions run with no question: `tabs`, `open`, `navigate`, `goto`, `observe`, `extract`, `screenshot` and `close`. Its acting actions ask: `click`, `type`, `fill`, `press`, `evaluate`, and any action the tool does not name. The acting actions `click`, `type`, `fill`, `press` and `evaluate` run with no question when the page they act on is served from a loopback address (`127.0.0.0/8`, `::1`, `localhost` or a host in `loopbackHosts`); any other page address still asks. The gate reads the live committed main-frame URL of the target tab, so a page that navigates off loopback asks again. A `navigate`, `goto` or `open` to an address that is not `http` or `https` (a `javascript:` or `data:` URL) asks too;
- call an MCP tool, or a tool that acts outside the box (`lsp`, and the computer tools).
- write to `fr://<name>` as `<name>` would run: the write's `content` is judged as that tool's arguments, and asks when it is not a JSON object. Empty `content`, `?` or `help` reads the device's docs and runs with no question. `proc://` (stdin, stop or mode of one of the session's own jobs or services) runs with no question. `conflict://` (resolving a merge conflict the session's `read` registered) runs with no question when the box is on, since the sandbox confines it; with the box off it asks. `agent://` messages a child, which judges its own calls.
- write, edit or `ast_rewrite` a path it cannot place by the tools' own rules: a leading `@`, a `scheme://` URL such as `file://`, a unicode space, or `~` with no home directory. A `write` to `database.db:table[:key]` or `bundle.zip:member` is judged as the database or archive file it writes; any other `:` is part of the file name.
- start a helper with `task` in a `cwd` outside the project folder, or on another `machine`. With no `cwd`, an item runs in the chat's own folder, unless its absolute `repo` is another git repository from the chat's, shared or not; that `repo` must lie inside the project folder. A `wait` or an `amend` runs with no question.

Under `project` and `always-ask` an approved write outside the project folder, or an approved `bash` that leaves the box, runs once; the next such call asks again. Under `write` and `yolo` no write outside the project asks.

The approval question names the reason in plain words: `runs a command without a safety box: bash` (or `eval`) when the box is off, and `opens an address that is not a web page: open` for a `navigate`, `goto` or `open` to a non-web address. The chat's approval row names the asking job (`this chat` or `helper <name>`), the tool, the folder and the command or write summary (a long command wraps at word boundaries onto further rows), answers `y` to approve and `n` or `Esc` to deny, and shows how many other requests wait.

The OS box is what makes unasked work safe. Under `sandbox.mode = "workspace-write"` (the macOS default) a `bash` command writes only the project folder, `sandbox.writeRoots`, the temp folders and, in a lane, the lane's own folder ([configuration.md](configuration.md#protected-paths-protectedpaths)), and reaches no network. The gate reads the command text only to decide when to ask; the box is what holds. The result check's agent gets a box of its own: bubblewrap where it runs, else Landlock on Linux, which lets a command write only its copy of the project and its temp folder and bind or connect no TCP or UDP socket, loopback included. Landlock is offered only with the Landlock ABI that denies TCP and UDP ports (ABI 10 or newer as the kernel reports it); on an older kernel without bubblewrap no box is offered. Where no box can be applied, the check asks you about each approval instead.

A write to a device path (`devicePaths` in `assets/config/deny-defaults.toml`: `/dev/null`, `/dev/std`, `/dev/tty`, `/dev/fd/`) writes no file, so `project` mode asks nothing for it and a protected path never matches it. `devicePaths` is built-in only: a deny file that sets it is refused.

When the box stops a `bash` command that must write outside the project, use the network or reach a local server, the model retries it with `leaveProject: true`. A boxed command that fails on the network (a name that does not resolve, a connect the box denies) gets a one-line note that says it ran without the network and names that retry. The rerun asks as above, and an approved call runs without the box. In `project` mode a yes to a network or `leaveProject` hold covers that command as typed, its working folder (`cwd`) and its `env` argument, for the rest of the chat: the same command in the same folder with the same environment runs with no question after it, with or without `leaveProject`. The same command in another folder or with another `env` asks again. The grant survives a chat rebuild (plan, vibe, model or switch) for the chat's lifetime. A command already granted that is re-approved for another reason keeps its granted leave: it runs released, not boxed. Publishing, a write outside the project folder, a mass delete, an unreadable command and a remote `cwd` still ask every time and are not remembered. The argument is in the tool schema only when the box can be released.

With the box off (`sandbox.mode = "off"`, the default on Linux), `project` asks before every `bash` and `eval` call, as `write` does. Print mode (`frank -p`) has nobody to answer, so a call that would ask is refused. A helper started by a chat has the chat to answer it (see below).

To let one tool run without a question, give it a policy in `[tools.approval]`:

```toml
[tools.approval]
lsp = "allow"
```

A `[tools.approval] session_query` rule no longer matches any tool, and `history_search` with `all_roles: true` takes the tier `session_query` had: `write` mode asks before it and runs plain `history_search` with no question.

A helper you start with `task`, and `hub`, run with no question: the helper works under the same rules. A helper follows the chat's approval mode. In `yolo` mode a helper's call that would ask is refused at once, with the reason, and the model can write the command another way. In `project` mode a call from a helper lane that `task` starts from a chat, one that would ask, is not refused: the question appears in the chat that started the helper, its reason begins `helper <name>:`, naming the helper and the command, and the helper waits for the answer. Each helper gets its own ticket, even for identical commands. Answer in that chat, or run `frank approvals list` in the project folder and use `frank approvals resolve <id> --approve` to approve or `frank approvals resolve <id>` to deny. The helper waits for the answer even after the chat finishes its reply. If that chat is closed, the ticket stays in `frank approvals list` until it is resolved, and the helper's call stays held.

When a ticket is resolved, the notice in chat keeps the request's reason, including the helper name when present, without repeating the tool arguments.

In `project` mode a command in the box may listen on and connect to this machine's own ports. A result check's Landlock box, on Linux where bubblewrap does not run, is the exception: it denies loopback too, so the check cannot serve a page and fetch it there (see [configuration.md](configuration.md#the-second-look-at-finished-work-hooksresultcheck)). On Linux (bubblewrap) each command gets its own network, so a server and its client must run in the same command. A `browser_session` call cannot reach a server that a `bash` command started inside the box.

A new Linux install turns the bubblewrap box on when `bwrap` works there. Otherwise the box stays off, and every `bash` and `eval` call asks.

Protected paths from the deny file block every write in every mode, whatever is approved (see [configuration.md](configuration.md#protected-paths-protectedpaths)).

# Seat write scope

A seat's `tools` list may give `write` a path scope: `"write(research/**)"` in its `agent.md`. The `write` and `edit` tools both check every path against the scope. The glob's root is a name in `tools.writeScopeRoots`, a map from root name to an absolute directory, and the literal directories before the glob's first wildcard are the allowed paths: `research/**` allows writes under `<root>/research`. In a lane, a scope whose root name is `scratch` resolves to the lane's own existing scratch folder `<lane folder>/tmp` (`$FRANK_SCRATCH`, which every lane gets, including a write lane in a shared checkout and a lane outside every repository) instead of `tools.writeScopeRoots.scratch`, and a `lanes.scratchWriteSeats` seat's shell scratch write root resolves to that same folder instead of `gate.scratchRoot`, so the seat writes in and cleans only its own lane scratch, never the shared scratch parent; outside a lane, or for any other root name, the root comes from `tools.writeScopeRoots` (and `gate.scratchRoot` for the shell scratch root) as before. A scratch-write seat's sandbox `TMPDIR` may be nested under that root rather than equal to `$FRANK_SCRATCH`. A seat cleans up only the files and subdirectories it created inside its scratch folder, by path, never its parent. The sandbox refuses a write outside that path, including a symlink that leads out of it: a write through symlinks is judged by the file the chain names, also when it does not exist yet, and a link loop is refused. In `project` mode a `write` or `edit` inside the seat's scope runs with no question, as work inside the project does. `frank role show <seat>` prints the entry as `tools_scope`. A seat with no `write` scope that the implementer rule names writes its checkout and its own lane folder's `tmp` (the folder `$TMPDIR` and `$FRANK_SCRATCH` name), and every other scoped seat in a lane also writes that same job scratch folder, verifier or not; another lane's folder is refused. A scoped seat's `write` and `edit` also accept a new scratch file under `/tmp` or `/private/tmp`, the same temporary folders the shell's redirect and `tee` exception allows: the first name under the temp root may not be `frank-land`, `frank-build-slots` or `frank-daemon-machine.guard`, and both the path as written and its symlink-resolved place must stay under the temp roots, so a link from `/tmp` to a refused folder is refused. the user's files, the main checkout, live Frank data and the other scope roots stay refused, and the kept-path and `/freeze` limits still apply.

- **Unmapped root.** A scope whose root is not in `tools.writeScopeRoots` does not stop the seat. The seat runs with no `write` tool, its `tools_allow` drops `write`, and the seat prints one line that names the root and the key to set. The built-in default map carries only `scratch` (`/tmp/frank-verify`, the verifier seat's scoped write), so a seat that names any other root needs the key in `settings.toml`.
- **Bash.** A seat with a scoped `write` keeps the shipped `bashRefuse` rule for a shell redirect that writes a file, so `echo x > out.txt` in its `bash` call is refused with "use the edit tool instead of a redirect that writes a file". `echo x > /tmp/out.txt` is not refused: it writes into the temporary folder, the exception described under `bash` above. Writes through the `write` tool go through the scope. Quoted text is data, so a `>` inside it is not a redirect. An assigned value need not parse as a command, so a `>(` inside a quoted value, such as an SQL comparison with a subquery, is not a redirect. The commands inside it are still read, a value handed to something that runs it is matched as written, and a command naming `sqlite3` beside a dot command keeps the strict reading. The database word of an `sqlite3` may follow output-format options (`-header`, `-csv`, `-list` and the like, or `-separator`, `-nullvalue`, `-newline` with their value), so a variable there is data; `-cmd`, `-init` and any other option keep it refused. When the first word of an assigned value is unknown, as in `g=$(date)`, `g="$(date) built"` or `g=built$(date)`, quoted text stays data only when every program that runs, substitutions included, is one of `:`, `basename`, `cat`, `cd`, `cut`, `date`, `dirname`, `echo`, `exit`, `for`, `grep`, `head`, `ls`, `mkdir`, `pwd`, `return`, `sleep`, `tail`, `tr`, `true` or `wc`, written without a path, and no assigned value names a shell or `eval`; the command has no backtick, backslash, brace, `#`, `[`, `((`, `$'`, `$"`, process substitution or heredoc; and it sets no all-capitals name of two or more letters such as `PATH`. An assigned `$((...))` value counts as known only when it is made of number literals, operators, parentheses and `$(date +FORMAT)` substitutions where FORMAT is one or more of `%s %Y %m %d %H %M %S %j`. `date` substitutions count only when the command does not set `PATH` (or run unreadable text), defines no function, and runs only the data programs listed above or `sqlite3`. A variable, any other program, a pipe, an environment prefix, or a nested `$((..))` leaves the value unknown. Arithmetic never counts when the command contains a backtick, backslash, brace, `#`, `[`, `$'`, `$"`, process substitution or heredoc, or names `sqlite` beside a dot command. When the value starts with a literal word, as in `msg="built $(date)"`, quoted text stays data as it does with no assignment. Otherwise the text is read as written. `sh -c`, `eval`, a pipe into a shell and unparsable text always match as written. The scope does not extend to other shell commands; the bash rules in `safety.bashRefuse` name the write forms they refuse.
- **Main checkout.** In a lane whose cwd is a linked worktree, the file tools (`write`, `edit`, `snapshot` restore, `ast_rewrite` and the media output tools) refuse a target that resolves inside the main checkout and outside the lane's own worktree, in every `sandbox.mode`, with the message `<target> is in the main checkout <main>, which this lane may not write; write <worktree>/<same path> in its own worktree instead`. Reads are unchanged. A seat's configured write scope (`tools.writeScopeRoots`, for example a researcher's report directory) is exempt, and a lane whose cwd is the main checkout itself is unaffected. The rule does not cover shell commands: with `sandbox.mode` off, a bash redirect is not judged.

The user can narrow writes further for one session with `/freeze <dir>` (see [tui.md](tui.md#limit-edits-with-freeze)). The limit is recorded in the session log, so a resumed session keeps it and a rewind does not lift it; the newest setting, `off` included, also survives `/rewind`, `/fork` and `/clone` followed by a resume. `write`, `edit` and the other file tools that pass the same check then refuse a target outside `<dir>`, after the seat write scope and sandbox rules have passed, with `the user limited edits to <dir> with /freeze, and <target> is outside it; only the user can lift the limit`. It is not a sandbox: shell commands, eval code and the lanes the chat starts are not covered (for shell commands, see `sandbox.mode` in [settings.md](settings.md#keys)).
