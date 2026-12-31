# frank usage

`frank usage` prints the call totals the metrics index holds: calls, tokens, cost and timing,
filtered by the flags and grouped by `--group-by`. Its cost is split into paid and list money and
account use; see [Paid, list and account use](#paid-list-and-account-use).

## Plain report and catch-up

A plain `frank usage` reads what the metrics index already holds. It does not re-read session files: each call is written to the index as its session makes it, so the call rows are current without a walk of the sessions root. The exception is `trigger`: the live write leaves it unset until a catch-up stamps it, so the trigger group takes the writable path. The plain report is the call report with no `--rebuild`, no `--prune`, no `--tool`, no `--group-by` of `tool`, `lane`, `task`, `trigger` or `cause`, and no view flag (`--units`, `--builds`, `--landings`, `--lanes` or `--issues`). When the index does not exist yet, or its rollup generation is stale, a plain report takes the writable path.

Calls the live write missed, and the data a plain report does not read (`--tool`, and the `tool`, `lane`, `task`, `trigger` and `cause` groups), come from a catch-up over the session files. The daemon runs that catch-up every `sessionSearch.archiveSecs`; `0` turns the daemon's pass off. `frank sessions archive` runs it too. The reports that run the catch-up on each command are `--rebuild`, `--prune`, `--tool`, `--units`, `--builds`, plain `--landings`, and the `tool`, `lane`, `task`, `trigger` and `cause` groups. `--lanes`, `--issues`, `--landings --group-by` and `--source cli-proxy` return before the catch-up and do not run it. `--group-by session` stays a plain report, but it reads each listed session file for its kind, message, turn and tool-call columns.

The Runs out block asks the local daemon for its forecast rows. It waits at most `panel.probeTimeoutMs` (default 1000 ms) for the daemon's hello and its answer together. A daemon that does not answer in that time prints `frank: no daemon forecast: the daemon did not answer: ...` on stderr, and the rest of the report still prints.

## Grouping

`--group-by <key>` picks the rows. With `--from-calls` it reads the `call` rows; without it, it reads
the rollup and, for the newest window the rollup does not cover, the `call` rows.

- `lane`: the lane a call ran as. A call the lane runtime indexed carries its lane id, the same id its
  `lane_runs` row holds. A call of a lane this machine placed on a peer carries the id this machine
  lists it under, not the peer's own id. A call written before that, with no lane, takes the lane of its session from
  the `lane_runs` table (read at report time; nothing is written). A call whose session no lane ran
  is a root or chat session and groups as `chat:<role>` (for example `chat:root`). The groups sum to
  the total of the calls in the window. Lane grouping always reads the `call` rows (never the
  rollup), because the attribution joins `lane_runs` at report time.
- `model`, `provider`, `account`, `day`, `session`, `outcome`, `tool`, `purpose`, `fingerprint`:
  the call's own column.
- `trigger`: what started the lane that made the call.
  - `person`: a lane started by `frank lane spawn` or by a chat's `task` call.
  - `schedule`: a `frank schedule` fire.
  - `pool`: a `lanes.refill` launch.
  - A lane started by another lane, and a revive, take the trigger of the lane they came from.
  - `chat`: a root or chat session's own calls.
  - `unknown`: a lane call whose trigger was not recorded. Every lane row from before the column is
    one, because old rows are not filled. A live lane's call also reads `unknown` until the next
    catch-up reads its session file, which stamps the trigger from the header. The daemon's archive
    pass, `frank sessions archive` and each report listed in [Plain report and catch-up](#plain-report-and-catch-up) run that catch-up.

  Trigger grouping always reads the `call` rows, so the groups sum to the total, and it runs the
  catch-up first, so a lane call the live write left `unknown` is stamped before the groups print. Example:
  `frank usage --since 24h --group-by trigger`.
- `task`: the task a call worked on, with its tokens and cost: `frank usage --since 24h --by task`
  (`--by` is short for `--group-by`). The name is `lane_runs.unit` in the sessions archive, read at
  report time through the call's session: the `fix/<unit>` branch, else the lane's label. A reviewer
  or verifier lane carries the unit of the writer whose READY commit it judged, so its spend adds to
  that unit's row. Any other child lane is a row under its own name, not its parent's.

  A call with no recorded task goes to one `?` row (`null` in `--json`): a chat's own call, a call
  another machine relayed through this one, a lane with no label, a reviewer or verifier whose unit
  could not be settled, and a lane the archive has not read yet (`frank sessions archive` reads it).
  Task grouping always reads the `call` rows, so the rows, `?` included, sum to the total. The cost
  is already the model catalog's price where `cost_source` reads `catalog`, so there is no second
  retail price column.
- `seat`: `frank usage --group-by seat` (also with `--from-calls`) prints the `--lanes` view over
  `lane_runs`, not the call report: the command selects that view when every `--group-by` name is
  `role`, `seat`, `playbook` or `profile`. Calls cannot be grouped by lead: the metrics index stores no parent
  lane; the parent is `lane_runs.parent` in the sessions archive.

Example: `frank usage --since 6h --from-calls --group-by lane`.

The grouping code is `crates/frank-archive/src/metrics/query.rs` (`GroupBy::key_sql`,
`load_session_lanes`); the command is `crates/frank-diagnostics/src/usage.rs`.

### Setups in the lanes view

`frank usage --lanes --group-by profile` prints one row per named setup, from `lane_runs.profile` in the
sessions archive. `--lanes` groups by `lane`, `role`, `seat`, `playbook`, `model`, `profile` or a
comma-separated mix, whose columns print in that order however the names are given. With no `--group-by` it
groups by model and playbook.

`frank usage --lanes --group-by lane,profile --json` lists each lane run with its setup: one object per
lane id in `lanes`, each with `lane`, `profile`, `runs` (always 1) and the same statistics as any other
group.

```json
{"lanes": [{"lane": "lane-12", "profile": "fast", "runs": 1, ...}, {"lane": "lane-13", "profile": null, "runs": 1, ...}]}
```

- `lane` needs `--lanes`. Without it, `--group-by lane` is the call report and `--group-by lane,profile` is
  an error.
- A run with no setup name is its own group: `null` in `--json`, `-` in the text table. It ran on the
  default setup, or its setup was not recorded, as on a row older than the column. The archive stores both
  as NULL, so the report cannot tell them apart, and it never guesses a name. Rows archived by an earlier
  build may name `default`; they group under that name, apart from the NULL ones.
- Grouping only splits the runs. Over the rows, `runs`, `excluded`, `unpriced`, `landed`, `settled` and each
  `total` sum to the same numbers as `frank usage --lanes` over the same window.

### Bake-off runs in the lanes view

`frank usage --lanes` compares models on real work, so it leaves out every bake-off run: a
`lane_runs` row whose label starts with `Bake:`. A run with no label is real work and counts. When
the window (`--since`, `--until`) held such runs, the text ends with `left out: 1 bake-off run` (`runs` for
more than one), and `--json` carries the count as `bakeoffRunsLeftOut` beside `lanes`; with none left
out, neither appears. The label rule is `BAKE_LABEL_PATTERN` in
`crates/frank-archive/src/session_archive/bakeoff.rs`, which the archive's bake-off tags use too.

## Metrics index build

Opening the metrics DB on the write path creates only the narrow `call_ts` index on
`call(ts_ms)`; it never creates the wide `call_ts_tokens` index there. Serve and panel token
reads open read-only and never migrate or create indexes: their queries filter on `ts_ms`, so
they use `call_ts` until the wide index exists, after which the planner uses `call_ts_tokens`
automatically.

The wide index is built in the background by the archive pass via the index writer thread
(`record_catch_up` in `crates/frank-archive/src/index.rs`), on the single per-DB writer
connection, deduped to once per DB per process. The write's lock-wait is bounded by the writer
busy timeout (35s) with one retry; the build itself runs to completion on the writer thread and
the archive pass waits for it (the `record_catch_up` flush) before finishing, so process exit
cannot abandon it half-built. And `ensure_wide_index`
(`crates/frank-archive/src/metrics/schema.rs`) runs CREATE before DROP `call_ts`, so a `ts_ms`
index always exists.

The first panel read after an upgrade may do table lookups until that background build finishes,
but time-to-ready no longer waits for a whole-table wide-index build on open. In a mixed-version
rollout an older binary can recreate `call_ts` on open, so this build drops it again on the next
open; no build drops the wide index, so it is built only once. Until every running binary is
upgraded, such an open can therefore pay one narrow-index rebuild.

`ensure_wide_index` also builds the partial index `call_rate_limit` on `call (ts_ms)` with
`WHERE rate_limit LIKE '%ratelimit-unified%'` on that same writer thread. It holds only the rare
response-header rows the account-use estimate reads, and the estimate's query repeats that exact
literal predicate so the planner uses the partial index.

## Key presses and stall lines

The mapped key RPCs (the queue, model and thinking cycles, and the picker session search) run off
the event thread beside the loop, so typing stays responsive while a slow RPC is in flight. A small
number of key paths still complete their RPC inline (sidechat send, picker scope/sort/rename
refresh, agent cancel); for those, the stall line's `sub=` names the exact key path, so the wait is
attributable. When a loop turn still exceeds `chat.stallMs`, the `stall` line it appends to
`chat.log` names the slowest RPC (`rpc=`) and, for a key press, the key sub-phase (`sub=`).
After those fields it names the slowest timed step of the winning phase: `step=` and `step_ms=`,
for a `layout` or `paint` line the slowest span of the frame's render, and for a mouse `input` line the
slowest call of the mouse path (`step=- step_ms=0` when nothing was timed). A slow daemon
feed wake writes the same `stall` line with `phase=daemon_event event=feed`.

## Paid, list and account use

Money the user pays and use of the user's accounts are two numbers, never added together. The split follows the
provider kind in `assets/config/models.toml`: `kind` on each shipped `[[providers]]` row, plus the top-level
`[provider_kinds]` table for a provider id with no shipped row
(`crates/frank-ai/src/catalog.rs#ProviderKind`, read by `crates/frank-archive/src/metrics/cost_split.rs`):

- `account`: a plan with a usage limit. Shipped: `anthropic`, `chatgpt`, `xai`, `opencode` (an OpenCode Go key is a plan).
- `paid`: charged per use. Shipped: `openai`, `google`, `openrouter`, `deepseek`, `zai`, `vercel-ai-gateway`,
  `anthropic-api`, `vercel`, `vercel-novita`, `vercel-modal`, `vercel-bedrock`, `mistral`, `groq`, `together`,
  `cerebras`, `wafer`.
- `local`: no bill and no plan. Shipped: `ollama`, `lm-studio`, `llama.cpp`.
- `unknown`: a provider with no `kind`, or one the shipped file does not name. It is in neither total.

The rule is the shipped `models.toml` as `frank-ai` loads it. A user `[[providers]]` row does not set a kind, so
a new provider id you add is `unknown` unless `[provider_kinds]` names it. Add the kind there as `id = "paid"` (or
`account` or `local`), not as a catalog row: a shipped-style `[[providers]]` row for the id would enable or disable that provider.

### Text table

The `cost` column is replaced by `paid`, `list` and `use`, after `cost_source`. A legend line prints above the
table:

- `paid`: dollars paid per use.
- `list`: account use, what it would cost at list price. It is not added to `paid`.
- `use`: the estimated share of the account's 5-hour or weekly limit, written `5h 3.2% est` or `wk 1.2% est`,
  or tokens (`1.2B tok`) where no reading exists. With more than one account each line starts `account: <name>`.

`-` marks a split that holds no cost, or no account use.

### JSON

Totals and groups keep `cost_nano` and `cost_usd` and add `paid_cost_nano`, `paid_cost_usd`, `list_cost_nano`,
`list_cost_usd`, `account_tokens` (input, output, cache read and cache write tokens of the account calls) and
`account_use`, an array of `{account, provider, tokens, fiveHour, weekly}`. Each of `fiveHour` and `weekly` is
`null` or `{percent, accountPercent, observedAtMs, resetsAtMs}`: `percent` is the group's estimated share and
`accountPercent` the account's own reading, both in percent.

### Estimation

An account is in use only when it has a successful call in the report period. Each window's reading is the newest
quota snapshot (`account_quota_snapshots`) or the newest `anthropic-ratelimit-unified` response header in the report
window, whichever is later, a snapshot winning a tie. A group's `percent` is that reading scaled by the group's share
of the account's tokens in that window. A window with no reading, or with no tokens, gets no estimate, and its use
shows tokens. Quota-window token sums read whole UTC days from the daily rollup and read `call`
rows only for the partial day edges at the window's bounds.

A copied row (`copied = 1`) is the call it was copied from, so the call and rollup queries count it once by
reading only `copied = 0` rows. The rollup's structure revision changed for this, so an existing rollup is rebuilt.

### Unpriced calls

A stored call with no price (`cost_nano` NULL, tokens used) takes its price from the model's current row in `models.toml` on the next writable open of the metrics index: the daemon's archive pass, or a `frank usage` on the writable path ([Plain report and catch-up](#plain-report-and-catch-up)). A plain `frank usage` does not price, so a call a catalog change would price shows `-` there until one of those runs. Its `cost_source` then reads `catalog`. The price is the same `ModelCost::cost_of_request` used at write time. A cache write with no one-hour split is priced at the five-minute rate unless the request asked for one hour. An Anthropic write with no split and a one-hour ask stays unknown, and so does every stored Anthropic row with no split, because a stored row does not record the ask.

- A stored price is never overwritten.
- A failed call with zero tokens stays unpriced.
- A copied row (`copied = 1`) is skipped, so a copy never counts twice.
- chatgpt is an `account` kind: its price shows under `list` (what it would cost) and account use, never under `paid`.
- Read-only opens (the portal Costs page, the daemon feed, a plain `frank usage`) never write. They show the stored prices after the next writable open.

Shipped prices: the chatgpt rows carry their list prices from https://ai-gateway.vercel.sh/v1/models, read 28 December. The two shipped gpt-4o rows (github-copilot and azure) use the openai/gpt-4o list price. The three local qwen rows ship with no rate, so their calls stay unpriced until you add one.

### When an edit to models.toml takes effect

The daemon reads the agent directory's `models.toml` again only when its fingerprint changes. `models_stamp` folds that file's path, length, mtime and ctime (`crates/frank-runtime/src/generation.rs#models_stamp`). `Catalog::is_stale` compares it (`crates/frank-runtime/src/generation.rs#Catalog`), and `reload_settings_if_changed` reloads on a change (`crates/frank-runtime/src/generation.rs#reload_settings_if_changed`). The only caller of `reload_settings_if_stale` is `refresh_next_turn` (`crates/frank-runtime/src/shared.rs#reload_settings_if_stale`, `crates/frank-runtime/src/runtime/chat.rs#refresh_next_turn`). A live chat runs `refresh_next_turn` before it sends each prompt (`crates/frank-runtime/src/runtime/chat.rs#send_sourced`) and when it reads compaction settings (`crates/frank-runtime/src/runtime/chat.rs#compaction_settings`). So an edit takes effect at the next prompt a live session sends, not when the file is saved. Relay reloads its cache at its next request (`crates/frank-runtime/src/relay.rs#RelayServer`), and `frank_ai::catalog::find` re-reads `models.toml` on each call (`crates/frank-ai/src/catalog.rs#find`). A call that still reads `unpriced` after an edit is priced at the next writable open, as above.

## Cost basis check

## usage_events turn_id

`turn_id` is the 1-based number of the user turn a `usage_events` row belongs to: the count of User and Custom messages up to the call in its session. It is NULL for calls ingested through the counter or job path, which has no entry chain to count. Rows that predate it are filled by the re-ingest that STRUCTURE_REVISION 8 forces. Input tokens per completed turn come from one query:

```sql
SELECT session_id, turn_id, SUM(input_tokens) FROM usage_events WHERE turn_id IS NOT NULL GROUP BY session_id, turn_id;
```

## Rule interrupts

A rule in the agent directory's `rules/` folder can interrupt a turn it says the model got wrong.
Two things fire one:

- **Matched reply text.** A rule with a `condition` fires when the reply's streamed text matches, so a
  reply that says it will read every file by hand gets the reminder on its next request.
- **A run of tool calls.** A rule with a `toolRun` table fires after `limit` calls to one of its
  `tools` with no call to its `without` tool among them, so a seat that makes eight `read`, `grep`,
  `find` and `bash` calls in a row with no `task` call is told to delegate the rest to an explorer
  batch or a Frank unit. The reminder comes after the batch's results, before the next request, and it
  fires again each time a run reaches the limit.

Either way the run appends one `rule-interrupt` message holding the rule's body, the next request
sends it as a user turn, and the model answers again. The chat draws each fire as its own card, with
the count from the second one ([tui.md](tui.md#rules-card)); the frontmatter keys and their errors are in
[configuration.md](configuration.md#rule-files).

A rule reads the reply's own prose, not what the reply quotes. A match whose first byte sits inside a
fenced code block, an inline code span or a straight double-quoted string (`"`) is skipped, so a rule
named in backticks, an error message shown in a fence and a phrase in double quotation marks fire
nothing. A span with no closing delimiter yet counts as inside it, because the reminder is decided
while the reply is still streaming. An inline code span ends with its own line, so a stray backtick
quotes no more than the rest of that line, and the rule can still fire on prose later in the reply.
The fence and span shapes are the ones the chat renders, and a fence line counts at any indent depth,
so whatever the reply shows as code or as a quotation is what the rule skips.

## Print mode

`frank -p` and `frank --mode json` (with a message) run the `frank-print` sibling when it sits beside `frank`. `frank` execs it with the same argv, so the sibling's exit code is the run's exit code; `exec` replaces the process, so no wrapper remains to change it.

`frank` execs the sibling only when every argv token is one of `PRINT_SIBLING_FLAGS` (`crates/frank-cli/src/run/print_sibling.rs#PRINT_SIBLING_FLAGS`, the source of truth) or directly follows one. Any other token refuses the exec, and so does a missing sibling or a failed exec. In each of those cases the print turn runs in-process, as it did before the sibling existed. Before parsing argv with clap for the handover, `frank` checks the raw argv (`crates/frank-cli/src/run/print_sibling.rs#argv_may_select_print`): unless some argument after `argv[0]` starts with `-` and contains `p` or starts with `--mode`, the check returns at once, so runs such as `frank --version` never build the clap tree for it. This changes which runs pay for the check, not which runs hand over. The sibling exists only on branch `frank/lane/lane-example` (commit `cb5b81f1c59`); on a branch without it, `frank -p` always runs in-process.

## `/loop` across a restart

`/loop <interval> <prompt>` sends the prompt again on each interval while the chat runs, until
`/loop stop` or a `chat.loop*` cap ends it ([settings.md](settings.md)). A refresh of the chat,
by `/restart` or onto a new build, carries the loop over: its prompt, interval, run count, caps and
next due time. A run that fell due during the restart is sent once. A stopped loop stays stopped,
and a chat started any other way runs no loop. Quitting the chat, or a chat that dies without a
refresh, ends the loop. Source: `crates/frank-chat/src/loop_mode.rs#ActiveLoop`.

## Lanes on a separate volume (macOS)

`frank init --volume NAME` makes an APFS volume for lanes, projects and scratch files, and points `lanes.workspaceDir` at it. Frank never runs it unasked. The steps, the password-free mount and the `init.volume*Dir` keys are in [cli-subcommands.md](cli-subcommands.md#frank-init---volume-name-a-separate-apfs-volume).

## Command lines

One line per command that has no other docs line. Each restates the binary's own help text.

- `frank list` (`frank list themes`): Check what this install loads: `frank list themes` loads every theme strictly. Source: `frank list --help`.
- `frank panel`: Run the whole side panel in this terminal, fed by the daemon, with no chat. Read-only. q exits. Source: `frank panel --help`.
- `frank daemon send --no-wait`: Queue the turn and return once the daemon accepts it, without waiting for the turn; a prompt the daemon refuses exits non-zero and prints the daemon's error. It returns once the message is written to the transcript, or, while a turn runs, to the session's saved queue, so a daemon killed after that still has it. A turn that waits for a slot or a prompt hook delays the return. With `--json` it prints the object with a null reply. Source: `frank daemon send --help`.
- `frank decide` (alias `frank decisions`): Classify a message, rate a reply, decide the tool-use check's ask, list the principles a message should load, or list the decision calls already recorded. Subcommands `classify`, `principles`, `tool-use`, `rate` and `list [--last N]`. Source: `frank decide --help`.
- `frank help`: Print this message or the help of the given subcommand(s). Source: `frank --help`.
- `/add`: Add a provider: base address, then the API key (the key is never logged). Source: `crates/frank-chat/src/commands/add_provider.rs#run`.
- `/catchup`: Show what arrived while the chat was away. Source: `crates/frank-chat/src/commands/catchup.rs#run_catchup`.
- `/back`: Return the viewport to where you left it. Source: `crates/frank-chat/src/commands/catchup.rs#run_back`.
- `/new` (alias `/clear`): Start a new session; the old one stays saved. Source: `crates/frank-chat/src/commands/new.rs#run`.
- `/cls`: Clear the view only, keeping context. Source: `crates/frank-chat/src/commands/cls.rs#run`.
- `/fast`: Turn fast mode on or off for the main model's requests. Source: `crates/frank-chat/src/commands/fast.rs#run`.
- `/model [term]`: Switch to the model `term` names exactly, else open the model picker filtered by it. Rows whose model id matches every word typed come first, ahead of rows only the provider or display name matched. With nothing typed, the current model is first and the default second, then the rest by provider, then display name, then id; the rows show the id, not the display name, and this order is deliberate (commit d57ae171a). `ctrl+p` (`app.pick.saveDefault`) switches to the highlighted model and, if the switch succeeds, saves it as the default. The last row of the list names it and its keys: `Model: Enter use · Esc · ctrl+p default · type to filter`. The `/theme` list ends in `Theme: Enter save · Esc restore · preview on move`, and the `/profile` list in `Profile: Enter select · Esc cancel · type to filter`. These rows are the theme texts `modelPickHint`, `themePickHint` and `profilePickHint`, so they do not follow a rebound key. Source: `crates/frank-chat-state/src/state/input.rs#id_matches_first`, `crates/frank-chat-state/src/state/input.rs#pick_list`, `crates/frank-chat/src/cmd_model.rs#model_items`.
- `/reload`: Reload the Claude plugins, skills and seats. Source: `crates/frank-chat/src/commands/reload.rs#run`.

## Subscription windows

The usage poll reads the subscription windows of each OAuth account whose provider is `anthropic`, `xai` or `chatgpt`, and of each `opencode` account with an OpenCode Go key. Each window is stored per account, and `frank accounts` shows the highest used percent among an account's active windows as `usage left`. `hours left` says how long those windows last at their current pace (see [`frank accounts`](cli-subcommands.md) for its values). Beside it, `api value` shows the API-priced spend of that same window since its cycle began, summed from the stored call costs; the cycle begins at the previous stored reset, ignoring small drift in a re-stated reset time, and an account with no active plan window reads `n/a` there. A budget draws on plan usage left while `api value` shows the same window's use at API rates. Each stored window's availability is `active` (reported, and no non-expired window of the account is at 100% used or more), `exhausted` (reported while any non-expired window of the account is at 100% used or more), or `inactive` (the endpoint no longer reports it). A full window whose `cycle_end_ms` has passed is treated as reset (0% used) and does not make the account `exhausted`. Readers such as `frank accounts` and the runs-out forecast read both `active` and `exhausted` windows. The poll of each provider reads its own endpoint:

- `anthropic`: `GET` of `accounts.usageBaseUrl` with `/usage` appended, sending the login's access token and the `accounts.usageBeta` token. Source: `crates/frank-ai/src/oauth/usage.rs` (`fetch_claude_usage`).
- `xai`: the weekly credits window, else the monthly included quota. Source: `crates/frank-ai/src/oauth/usage.rs` (`fetch_xai_usage`).
- `chatgpt`: `GET` of `accounts.chatgptUsageUrl` (default `https://chatgpt.com/backend-api/wham/usage`) with the login's access token, a `ChatGPT-Account-Id` header from the login's account id, and `originator: codex_cli_rs`. The windows are `rate_limit.primary_window` and `rate_limit.secondary_window` when that is not null. Each window's id comes from `limit_window_seconds`: `five_hour` for 18000, `seven_day` for 604800, and `{seconds}s` for any other length. A window without `used_percent`, `limit_window_seconds`, or a reset is skipped. The reset is `reset_at` in epoch seconds, else now plus `reset_after_seconds`. A ChatGPT login without an account id is an error; run `frank login chatgpt` again. Source: `crates/frank-ai/src/oauth/usage.rs` (`parse_chatgpt_usage`, `fetch_chatgpt_usage`).
- `opencode`: `GET` of `accounts.opencodeUsageUrl` with the account's key as a bearer token. The windows are `usage.rolling`, `usage.weekly` and `usage.monthly`, stored as `opencode_rolling`, `opencode_weekly` and `opencode_monthly`. `percent` is the used percent and `resetsAt` is an RFC 3339 reset. A 403 skips the account with a warning that names it, and a 401 is a failed poll. Source: `crates/frank-ai/src/oauth/usage.rs` (`fetch_opencode_usage`).

The ChatGPT endpoint is the global setting `accounts.chatgptUsageUrl`. A failed read is a warning, and the other accounts still poll.

The daemon logs a poll warning (a skipped account or a failed one) when it first appears, and logs `usage poll no longer reports: <warning>` when it stops being reported. An account whose login an earlier poll refused is skipped with ``usage poll skips account '<label>': its login was refused; run `frank login` again``, with no refresh sent.

`frank status --json` reports the daemon's last poll under `accountUsage`, one object per account with `windowPercent`; see docs/cli-subcommands.md.

## Runs out

`frank usage` ends its text report with a runs-out forecast block: one line per active stored quota window (`<account> <window_id>`, where `<account>` is the account's shown name as `name (label)` when it has one, else its label), per account balance, per non-zero `lanes.dailyMaxUsd`, `lanes.refillMaxUsd` or `lanes.refillMaxUsagePercent` cap, and per running capped lane or capped lead tree the local daemon reports. Its header names the lookback the hourly rate covers, for example `(6h rate)` at the default. `--json` carries the same rows in a `forecast` array.

Each row has a `subject` (`kind`: `window`, `balance`, `daily`, `refill`, `lane` or `tree`), an `axis` (`usage_percent` or `usd`), `limit`, `used`, `per_hour`, `runs_out_ms`, `resets_ms` and `outlook`. A window row appears for every active stored window, using its newest reading; its hourly rate is the climb between the first and newest reading in the lookback divided by the time between them. A window under its limit whose readings in the lookback are less than half the lookback apart (or number fewer than two) prints `no rate` and reads `unknown`, while a window already at its limit reads `out now`. A balance row's `limit` is the remaining balance and `used` is 0. A refill row with `axis` `usage_percent` is the Refill usage row, read from `lanes.refillMaxUsagePercent`, whose `limit` is the points cap and whose `used` is the highest window's climb since local midnight. Balance rows appear only for accounts with a stored reading. The rate is the usage climb over the lookback for a window, the fall between the first and last balance readings in the lookback for a balance, and the spend over the lookback for a daily or refill cap. The lookback is `accounts.forecastLookbackMins` minutes (default 360). `outlook` is `out`, `runs_out`, `resets_first`, `flat` (no climb) or `unknown` (no rate yet). A window's climb counts only the positive steps between consecutive polls, so a drop reads as a reset. A balance with no history, or a spend cap with no priced call, reads `unknown`. When no window row is stored the block says so in place of the header list; balance and spend lines still follow. The `lane` and `tree` rows come from the local daemon's `Op::Status` reply (`DaemonStatus.forecast`, one `ForecastRow` per running capped lane and per capped lead's tree): a `lane` subject carries the lane `id`, a `tree` subject carries the lead's root lane id in `root`, `limit` is the USD cap, `used` is the lane's spend or the tree's subtree spend, and `axis` is `usd`. The daemon keeps only running totals and no spend history, so those rows have no rate and no `runs_out_ms` until a rate is reported, and print `no rate`. A machine with no daemon socket simply has no such rows; a daemon that fails to answer adds a `frank: no daemon forecast` warning on stderr and the other rows still print. Source: `crates/frank-archive/src/metrics/forecast.rs`, `crates/frank-diagnostics/src/usage/runs_out.rs`.

A window row ends with ` api $N` when the window has a plan value (the API-priced spend since its cycle began, the figure `frank accounts` prints as `api value`), with `N` to two decimals. The row's `api_usd` field carries the same number in the `forecast` JSON array, and is `null` for rows that are not window rows or have no matching plan value.

## Advisor

The advisor is a second model that reviews each completed turn of the root chat and reports back to the agent. It is off by default (`advisor.enabled` is `false`). Source: `crates/frank-settings/src/lib.rs#AdvisorSettings`.

- **When it runs.** After a run's turn completes with no error and no cancel, the review runs once for that run, then the run ends. It runs only in the root chat: `build.rs` sets the advisor on only when the chat is not a lane. Source: `crates/frank-runtime/src/runtime/build.rs#assemble`, `crates/frank-runtime/src/runtime/chat.rs#run_messages`.
- **What it sees.** The messages the run added, taken from the window index recorded at the run's start, serialised as JSON in one user message. Source: `crates/frank-runtime/src/runtime/chat.rs#run_messages`, `crates/frank-runtime/src/runtime/chat.rs#advisor_review`.
- **Tools.** None: the review request carries `tools: None`. Source: `crates/frank-runtime/src/runtime/chat.rs#advisor_review`.
- **Instructions.** The system prompt asks for concrete, material mistakes, and asks for a short actionable note or exactly `NONE`. Source: `crates/frank-runtime/src/runtime/chat.rs#advisor_review`.
- **WATCHDOG.md.** The names `WATCHDOG.md` and `<project_config_dir>/WATCHDOG.md` go to `context::discover` with the working directory and the agent directory. Its content is appended to the review's system prompt. Source: `crates/frank-runtime/src/runtime/chat.rs#advisor_review`.
- **Feedback.** A note other than `NONE` (an empty note counts as none) is sent to the agent as a user message wrapped in `<advisory>` tags, and the agent runs one more turn. In the terminal chat, it draws as a card titled `Advisor: N notes`, with one item per note; `DO NOW:` and `RULE <n>:` lines receive their respective labels when expanded. A note with `RULE:` lines goes into the Rules card instead. The tags are not shown. Source: `crates/frank-chat-state/src/state/transcript.rs` (`advisor_entry`) and [tui.md](tui.md#advisor-notes-and-harness-messages). The stored message keeps the `<advisory>` envelope, which keeps the note out of the archived ask list. That turn is not reviewed again: the review is one `if` in the turn loop. Source: `crates/frank-runtime/src/runtime/chat.rs#run_messages`.
- **Failures.** A missing `modelRoles.advisor`, a failed or aborted review request, or a refused spend gate ends the review with a warning, `advisor: ...`, and the run is not failed. Source: `crates/frank-runtime/src/runtime/chat.rs#advisor_review`, `crates/frank-runtime/src/runtime/chat.rs#run_messages`.
- **Model.** `modelRoles.advisor`. Source: `crates/frank-runtime/src/runtime/chat.rs#advisor_review`.
- **Thinking level.** The review uses `thinkingLevelsByRole.advisor`, or `medium` when unset. It does not inherit the main chat's thinking level or `/fast` setting. Source: `crates/frank-runtime/src/runtime/chat.rs#advisor_review`.
- **Switching it on.** `advisor.enabled` in settings; `--advisor` for one run (`crates/frank-cli/src/args.rs#Args`); `/advisor on|off` in the chat (`crates/frank-chat/src/commands/advisor.rs#run`).
- **Actions.** When `actions.advisor` is on, a matched DO NOW command arrives with its output as a `<fact>` inside the advisory. See [Actions](configuration.md#actions) for the keys and an example.

### Worked example

An example checklist file, `WATCHDOG.md`, lists numbered checks. Take check 3, "Wrong tool": a `bash` call that runs `cat`. The review reads the transcript that holds that call, and it could return a note such as `Check 3: bash ran cat; use the read tool.` The chat then sends `<advisory>` with that note to the agent, which runs another turn and uses the read tool. This shows the mechanism; it is not a recorded run.

## Memory attribution

`tools/mem-attribute.py --scenario S1|S2 [--lanes N] [--runs N] --binary <dhat build> [--out TSV] [--root DIR]` drives tools/agent-cost-ramp.sh on a dhat-heap build and prints one ranked table of footprint dirty bytes per subsystem for the daemon and its frank children. Each subsystem row is the dhat live heap at the process's global peak grouped by its first `frank_<crate>::` frame. The table also has tokio stacks, allocator-held dirty, non-heap dirty, allocator-held reclaimable pages and residual rows, which sum to the footprint dirty total. `--root` must be under `/tmp`.

`tools/mem-attribute.py --dhat FILE [--dhat FILE ...] --pid PID [--out TSV]` prints the same table for one running daemon pid, from the profile file and `footprint -j`, without a ramp. Only dhat files whose recorded pid is `PID` are read (no match exits non-zero), and the footprint is that same pid's entry in the document. A daemon writes its profile only at exit, when its pid is gone, so `--footprint FILE` takes a `footprint -j` JSON saved from that pid while it ran instead of reading the footprint now.

The dhat build is `CARGO_TARGET_DIR=<scratch> tools/build-slot.sh <unit> cargo build -p frank-cli -p frank-daemon-bin --features frank-cli/scripted,frank-daemon-bin/dhat-heap`. The feature is off by default and in no test or release build. `FRANK_DHAT_OUT` names the profile file, and the process id is appended to it. A daemon writes its profile when it returns from main, which a stop whose drain settles does. A stop that hands its lanes to the next start, a drain that times out, a second stop signal, or SIGKILL exits without writing it.

S3, S4 and S5 print `unsupported:<scenario> <reason>` and exit 2.

## ACP (`frank acp`)

`frank acp` serves the Agent Client Protocol over stdio. `initialize` advertises:

- `loadSession: true`: `session/load` reattaches a session the daemon already holds, by its `sessionId`, in the `cwd` given. It returns `{}`. Before the reply, it sends the earlier user and agent messages back as `session/update` frames of type `user_message_chunk` and `agent_message_chunk`, so an editor can redraw the conversation. An unknown `sessionId` returns `-32602`.
- `promptCapabilities.image: true` and `embeddedContext: true`; `audio` stays `false`.
- `session/prompt` accepts `text` blocks, `image` blocks with `data` (base64) and `mimeType`, and `resource` blocks whose `resource.text` is appended to the message. An image-only prompt is accepted. An `image` block with only a `uri` is refused, and any other block type is refused with `Only text prompt blocks are supported`.
- `mcpCapabilities: { http: true, sse: false }`: `session/new` and `session/load` accept the editor's `mcpServers` for that session only. A stdio server is `{name, command, args, env}` with `env` as `{name, value}` pairs; an HTTP server is `{type: "http", name, url, headers}`. Each connects beside the configured servers in `mcp.json`, is never written to it, and is connected again when the session reattaches after a daemon restart. A server whose `name` matches a configured one replaces it for that session. The editor's `env` and header values are sent as written: unlike `mcp.json`, `$NAME` and a leading `!` are not expanded or run. An editor server never gets a grant stored by `frank mcp login`, so it authenticates with its own headers. Headers are not written to any file or log. An `sse` server, or any other `type`, returns `-32602`: Frank's MCP client has no legacy SSE transport. A session the daemon already holds keeps the servers it opened with: a `session/load` that sends a different non-empty `mcpServers` for it returns `-32602`, and an empty list or the same list reattaches as before.
