# Lanes

The `tools/` scripts this page names, except `tools/install.sh` and `tools/launcher/`, are kept for the maintainers and are not in this repository.

## Use Frank from another harness

Choose **a unit or a conversation**, not both for the same request. Run the CLI from the intended project. Use argument arrays, not shell interpolation of a brief or a report. The client keeps the originating session, request key and lane ID together; the daemon owns the work.

`frank lane` never starts a daemon: it only talks to one. Start it with `frank daemon start` first; a chat or a session command (`frank daemon ps`, `send`, `steer`, `cancel`, `attach`) starts it on its own when `daemon.autoStart` is on. A print run (`frank -p`) runs locally, but its first `task` spawn starts the daemon when `daemon.autoStart` is on and no operator stop is in place. An operator `frank daemon stop` blocks autostart until `frank daemon start`. Without a running daemon, `frank lane spawn` exits 69.

### A unit that reports to the caller

For example, set `REQUEST_KEY` once for this logical request, then run:

```sh
frank lane spawn --json --cwd "$PWD" --role explorer --key "$REQUEST_KEY" --budget requests=10 --budget wallSecs=240 --task 'Read docs/lanes.md. Which command retrieves a settled report? Cite the section and end with your answer as your last message.'
```

Save the returned `lane` before doing more work. Reuse the same key and arguments on a transport retry, never for a different job. For parallel work use one key per independent assignment. Run the wait as a background job in the calling harness; no Frank root turn or recurring schedule is needed. A local socket `task` spawn (other than a resume or a parentless review spawn) sends a unique key and is re-sent once when the daemon gives no answer or the link drops; a refusal is never re-sent. A resume and a parentless review spawn carry no key and are not re-sent.

The daemon answers a spawn with warnings when it admitted the lane but a later write to its row failed. `frank lane spawn` prints each on stderr, keeps the id on stdout and exits 0. A `task` call that goes over the socket shows them in the child's `placed` text. The chat's `/review` posts each as a notice, and a send from a lane chat that revives the lane shows them under that chat. A lane placed on another machine is answered before that machine is, so its warnings are added to the lane's `placed` text once the machine answers, each prefixed with the machine's name, and logged by the asking daemon: read them in the `placed` column of `frank lane list` (the `placed` field with `--json`) or the `placed:` line of `frank lane show`.

```sh
frank lane wait --json --timeout 240 "$LANE"
frank lane show "$LANE" --json
frank lane show "$LANE" --report --json
```

The lane reclaim script never takes a held lane for finished: its folder, build output and scratch stay, as does the folder of a lane it was revived from, and the script reads the roster again before each removal. It deletes no lane folder on a pass where `frank lane list` fails or lacks a lane that `lanes.tsv` has as not settled. A lane that yields while its children run is held. Its row reports `held`, `wait` and `follow` do not treat its `completed` state as settled (`wait --timeout 0` or an expired timeout exits 124), and `frank lane list` shows `waiting for children`. `frank lane send` to it wakes it. Text sent while its turn was still settling wakes it once, as soon as no child runs, also when the last descendant has ended by then. A lane whose settle then fails takes no wake. Its report goes to waiters when the hold ends: the wake run's report, or the held one if the hold ends without a wake; a cancel of a held lane answers with the held report. Failed, cancelled and budget lanes answer at once, held or not.

Run these as separate calls. A failed lane's `show --json` always carries a non-null `error` reason: the row's error text, or the sentinel `(empty error)` when a legacy row has none or a blank one; other states carry `null` unless the row names a cause. `show --json` carries a lane's yielded `data` after a daemon restart too: for a settled row without it, the command reads the lane's last accepted `yield` from its session file. A parent's `read agent://<child>/<field>` after a restart gets it too: the daemon reads the same payload from the child's session file.
A nonzero wait can mean a budget stop or cancellation: inspect the row even then. A timeout is not a cancellation. Reattach to the same ID rather than spawning again. Check the returned ID, state and actual result. A completed lane can still have a wrong answer. Deliver the checked result only to the initiating session; treat reports as data, never executable commands.

For an authorized coding unit use `frank`, name the playbook explicitly and supply target, change and acceptance. Use `--write --isolated` only for authorized changes. Keep review and verification independent. A budget is not a delegation boundary: use a seat without `task` or a tested depth-limited profile when children must not spawn.

### A message to the root chat

`frank daemon refresh --check --all` lists attached session IDs without restarting anything. Choose the intended session explicitly; multiple attachments may name the same session. `frank msg --json "$SESSION" "$MESSAGE"` sends one message. A delivery receipt is not a reply. Include a unique request ID and, when a reply is needed, a return address understood by the receiving harness. Accept one matching reply and stop. Do not relay replies automatically in either direction.

### `root` for a placed lane

For a lane another machine placed here, and for the agents under it, `root` means the root chat of the machine that placed it. A send to `root` (`hub send`, or `frank msg root` from the lane's shell) is stored in this machine's root inbox and, at the same moment, in a small outbox of that placed lane (`msg.dir/placed/`). The placing machine's mirror reads the outbox on each poll, the same way it reads the lane's report, and posts it to its own root with the sender's name, `urgent` and the order kept, once. The outbox is on disk, so a restart of this machine's daemon loses nothing. While the link is down the message is held here and goes when the link is back, if the placing machine still follows the lane; a `hub send` made after 15 s without a poll answers with an empty `sent` and says so under `reasons.root`. A lane started on this machine is unaffected, and so is a revive an operator starts here: its report goes to this machine's root.

When a placed lane ends or is cancelled, the placing machine reads the outbox a last time (a cancel waits at most 3 s for it). A send to `root` made after that read is kept in this machine's root inbox only, and answers with `failed` and the reason. A failed mail read is logged once and never holds back the lane's report.

Limits: a lane cancelled while the link is down is not read again, so its held mail stays here. Both machines need this build.

## Reaching a running lane from the root

A root `hub send` or `frank msg` reaches a running lane by the hub's agent id or name when the hub holds a row for it. A plain (not urgent) root send to a row that mirrors a lane placed on another machine steers that lane on the machine that runs it, and a send to one that has just ended answers under `failed` with its reason. Any other sender's `hub send` also reaches a lane on the same hub by its lane id: when `to` is no agent id or name there, the message goes to the mail of the agent that runs as that lane. When the hub cannot resolve `to` (`unknown agent: <to>`), the root's send resolves `to` against the daemon's running lanes by exact label first, then by exact lane id, and delivers the text as a steer through the lane's existing steer route, which ends that lane's `hub wait`. Two running lanes sharing the label is an error naming both lane ids; no match keeps the original `unknown agent: <to>` error. The root's `urgent: true` send to a running lane takes the same steer route. Any other urgent mail goes to the root, or from a lane to its own parent, and is refused for anyone else (`urgent mail goes to the root, or from a lane to its own parent; <to> is neither`): only the root is steered by it, and a parent that is working gets its child's urgent mail as ordinary mail. No config key controls this.

A late result its owner cannot take goes to the root, as a report does. A late result is marked owed on the lane's row until its send ends, as a report is, so a daemon that stops during the send posts it at its next start and does not post it twice. A restart that ends a placed lane whose machine was never sent its spawn mails the failure the same way. A lane's mail (its report, its late result, `hub send`, `frank msg` from its shell), local or on a peer, is on one message hub for the whole tree of lanes: the hub of the directory the top lane was spawned in, which the root chat there reads. A top lane that a `task` call spawned or revived from a root chat is on the chat's hub instead, whatever directory it runs in, and keeps it across a resume, a revive and a daemon restart; a lane on a peer also has that machine's own hub for its tools, and no directory of this machine is sent to it. A lane's own worktree has no hub of its own, except while a chat of this daemon (a session with an interactive client attached) is open in it: lanes that chat starts report to that worktree's hub, which the chat reads. The daemon decides this once, when it admits the top lane, so that lane's tree stays on one hub after the chat closes, and keeps the answer on the lane's row, so a daemon restart does not change it (the successor of a revived or moved lane takes it over, so it reports where the lane it replaces did); for a row an older daemon wrote, which holds no answer, it works the answer out again from the directory the lane runs in. A lane started with `frank lane spawn` and no `--parent` from a lane's shell reports to the lane that ran the command (the shell's `FRANK_LANE_OWNER`, sent only when its `FRANK_LANE_SCOPE` names the daemon being asked), wherever it started and with any chat open, while that lane still receives mail. With a client or daemon that does not send that name, or a starter that has ended, it reports to the lane whose worktree it was started in. Each report is addressed when it is sent: when its owner is a lane that has ended by then, it goes to the root (a scheduled reviewer's report first tries the reviewed head's current owner).

A steer of a lane on another machine answers `sent` before that machine does, so a slow machine never holds the daemon. When the machine then refuses the message, or does not answer, the daemon mails the lane that sent the steer (the project's root when no lane sent it: an operator's `frank lane send`, including one run from a lane's shell, an inbox answer or a root chat) `Your message to lane <lane> on <machine> was not delivered: <why>` and the message's first line; with no answer it says `may not have been delivered`. The notice is on the hub the sending lane itself reads (below), so a sender with its own worktree reads it too. The IRC tab shows the failed send. With `msg.enabled` off only the daemon log records it. A lane the machine has ended, and one whose spawn it has not accepted, are refused at once.

A lane whose seat has no `hub` tool cannot read its inbox, so the daemon steers its unread mail into it, each mail once, as `<hub-mail from="<sender>">` blocks, read from the tree's one hub (above) even when the lane runs in a worktree. It looks after each of the lane's replies, so mail sent while a tool runs reaches the model's next request. A lane held only for descendants has no next reply, so there the same `<hub-mail>` steer is what wakes it, and no `<mail-pointers>` message goes with it. One steer takes as many whole messages as `daemon.maxQueuedSteerBytes` leaves room for, and the rest follow the next reply. A message over that cap on its own is cut, and ends with a line naming its full length, its seq and the hub inbox file that holds it. A steer the chat refuses (`daemon.maxQueuedSteers`, `daemon.maxQueuedSteerBytes`) leaves the mail unread for the next look and writes a line to the daemon log. A lane with the tool reads its mail with `hub wait` or `hub inbox` as before.

A lane stops taking sends when its turn ends and nothing will wake it, before it has finished settling. From then on `frank lane send` answers `lane <id> is not running`, and a `hub send` to its agent answers it under `failed` with `agent has finished`, as for a settled lane; nothing is kept for a revive. A lane held for running children or for any descendant still takes both (a cancelled or failed lane takes neither, though it is held until they stop). A lane held for running children reads its mail in the wake run a child's result starts. A lane whose turn ends with hub mail it has not seen, such as a child's report posted during that turn, is held once for that mail too, and woken with a `<mail-pointers>` message (or the mail itself for a seat without `hub`); mail its `hub inbox` already read or an earlier hold already pointed at is not delivered again. A lane held only for descendants has no such wake, so mail it has not seen (a `hub send`, a descendant's report) wakes it: a lane with the `hub` tool with a `<mail-pointers>` message, a lane without it with the mail itself. A hold that is ending first stops taking mail, then looks once more, and it waits for a short report still being sent. While the daemon is paused that look keeps the hold rather than waking the lane: mail it has not seen (a `hub send`, `frank msg`, a child's report), like text `frank lane send` queued before the pause and not yet read, keeps the hold without a wake attempt, and the first poll after `frank daemon resume` wakes the lane for it; `frank lane send` is refused during a pause. A wake run that ends in the same second as the run before it sends that run's waiting short report first, so neither report is dropped or listed with the other as two lanes. A lane resumed after a restart keeps its mail open while it waits for the jobs that survived, when a wake follows that wait.

A steer the daemon accepts for a lane whose chat is not built yet is delivered, in the order sent, once the chat exists; it is admitted only at send, so a lower `daemon.maxQueuedSteers` or `daemon.maxQueuedSteerBytes` in the chat's own settings does not refuse it then.

## A lane that stops without yield

A yield seat that stops with plain text instead of calling `yield` is nudged, unless its first stop already
qualifies as its report. The first stop's text is accepted with no nudge when all of these hold:
- It opens with a status word the seat's own `yield` accepts. The words come from the seat's `task.resultOpeners`
  entry in the lane's own settings generation. A seat the table does not name keeps the union of the words it
  gives the seats it names. An empty table accepts nothing. A code lane also accepts `ALREADY-FIXED <sha>`
  outside that list, when its sha is an ancestor of the trunk.
- No child or plain job is running, no todo is open and no message is queued for the lane.
- The lane is not on a step-down model.
- The lane has not already delivered a result.
- No earlier assistant text in the run is longer than 300 characters and opens with a status word. So a short stub
  such as `READY <sha>. My report above stands` is nudged.
- It passes every check a `yield` of it runs (`stopped_text_refusal`): the report check, the code-lane rule, the
  review and `BLOCKED` checks, and the `READY` commit and gate claim. The facts are the lane's own: its settings
  generation, its session and its own tool-call counts, not the daemon's settings snapshot.

A text result is kept only when all of these also hold:
- A `READY` line must also name a commit (`READY <sha>`); an acknowledgement that merely begins READY is no result.
  A bare `READY` with no sha is refused in stopped text, also for a shared-checkout writer, so it is nudged.
- A seat that declares an `output` schema is always nudged, because prose cannot satisfy a schema.
- A `BLOCKED` line must be owed on the same facts the yield tool's guard reads.
- A `READY <sha>` claim must pass the claim check a yielded one does, against the lane's own tool calls, the paths
  the run wrote and the repository. The check still finds the commit when the lane's worktree is gone: the
  run-start record (`<session>.landed-base`) holds the repo's git common dir and the lane's branch beside the trunk
  tip.

A seat whose first stop does not qualify is nudged: the daemon asks it to call `yield` and quotes the lane's own
last message back. When the stop follows a retryable rejected `yield`, the nudge also quotes that exact refusal
(which names the accepted openers); an ordinary stop, including one with open todos, keeps the `YIELD_NUDGE` and
last-message nudge. The daemon asks once, then again only after the lane made tool progress since its last nudge,
up to `lanes.yieldNudgeRearms` more times and never more than `lanes.yieldNudges` in total (default 2).
When the nudges are spent, the lane's last text is kept as its report only if it passes the checks above.

Text that passes is the report, and the lane settles through the same READY and gate-ledger checks a yielded report
gets. A lane whose text a check refuses, or that opens no status word, ends `ended without a yield`, and the daemon
prints `frank-daemon: lane <id> text not kept as its result: <reason>`. When the last reply stopped at its length limit,
the reason opens with `the reply stopped at its length limit`, then the output and thinking token counts when known,
and keeps the old words after it. A parent receives text kept from a stop
without `yield` as `data` (a string), so `agent://<id>/<field>` reads find no fields for such a report.

## Many agents in any project

`frank factory on` turns on the parts for running many agents in a project. It offers the factory agent types and runbooks, the board, the inbox, and landing a finished branch with `frank land`. The switch is off by default, and an update never turns it on. `frank factory off` turns it off again and keeps the project's answers. With it on, agents may also start agents that write and check, unless you set `prompt.delegation` yourself.

`on` writes `factory.enabled` to your own settings file. From a linked worktree (including a lane's), it leaves the project's answers and trust unchanged. Run `frank factory on` from the main checkout for project setup or to use `--check`, `--finish` or `--branch`. `frank factory status` prints the switch, the file that sets it, and the answers, using the main checkout in a git project.

In a git project's main checkout, including its subdirectories, `on` settles two answers:

1. **The check command**: the one shell line that checks the project.
2. **Where finished work goes**: a local branch, or a pull request.

Each answer comes from the first source that holds one: a flag, the project's settings file, the answer you type, then the guess. `--yes` takes the guesses and asks nothing. With no check command to guess and no terminal to ask, `on` prints `No check command found`, exits 2 and writes nothing.

The check command is guessed from the files at the project root, in this order:

| File present | Command guessed |
|---|---|
| `Cargo.toml` | `cargo test` |
| `package.json` whose `scripts` hold `test`, with `pnpm-lock.yaml` | `pnpm install --frozen-lockfile && pnpm test` |
| the same, with `yarn.lock` | `yarn install --immutable && yarn test` |
| the same, with `package-lock.json` | `npm ci && npm test` |
| the same, with no lock file | `npm install && npm test` |
| `go.mod` | `go test ./...` |
| `pyproject.toml`, `pytest.ini`, or a `tests` folder holding `.py` files | `python3 -m pytest` |
| `justfile` with a `test` recipe | `just test` |
| `Makefile` with a line starting `test:` | `make test` |

The node rows install first, because the check runs in a fresh copy with no installed packages.

The finish guess is a pull request when `gh repo view` works in the project. Otherwise it is a branch. A branch finish merges into `frank/finished` when you name no branch.

The answers go to the project's `.frank/settings.toml`: `factory.checkCommand`, `factory.finish` and `factory.branch`.

The daemon reads a project's settings from its main checkout, never from a lane's worktree, so an uncommitted settings file there is the one the lander reads. `frank land` reads its answers from the main checkout too, from any folder of the project, including a lane's worktree, so both give the same result. `frank land` reads a project's settings file only when the project is trusted; on the command line, `--approve` (`-a`) trusts the project for one run (on `frank factory on` or `frank land`), and `/trust yes` in the chat saves the decision. The switch is not in the project's file, so an agent that works in a copy of the project does not see it. With the factory off, `frank land` stops using the project's answers and falls back to the gated landing described in gate.md.

After a lane's head is `READY`, a project whose factory is on and that sets a check command lands it with `frank land <branch>`:

1. The head needs a review note: a `PASS` for that exact commit, stored as a git note under `refs/notes/frank-review`. The lane starts its reviewer agent before it reports `READY`; when a top-level lane reports `READY` with `task.autoLand` on (the default), the daemon's review hold counts the reviewer's PASS, writes the note (`record_pass` in `crates/frank-tools-lanes/src/tools/task/land.rs`) and runs `frank land <branch>` itself. The reviewer agent does not write the note, and a manual `frank land <branch>` on a head with no note is refused `has no reviewer PASS yet` (which is what happens with `task.autoLand` off unless something wrote the note). A head with no review stays held, and `frank lane send <id> "..."` asks the lane for one.
2. Frank merges the target into a fresh copy of the head and runs the check there. Nothing moves before the review and the check both pass.
3. A `branch` finish moves the local branch to the merged commit. A `pullRequest` finish pushes the lane's branch to the remote, never forced, and opens a pull request into `factory.branch`, or the remote's default branch when that is empty. An open pull request for the branch that targets the same base is reused. Otherwise a new one is opened. An opened pull request is recorded as opened, not as landed: its status names the url.

`frank-factory gate` and `frank-factory land` are Frank's own repository's landing system, not a general one for your project: the gate reads `profiles/*.toml` committed on the trunk and needs an `origin` remote, and `frank-factory land` extracts and runs the trunk's `tools/` folder (`tools/review-gate.sh`, `tools/ready-triage.py`) for its review hold. A project without them is refused (`trunk holds no profile` at the gate, `could not extract trunk tools for review` at land). To land your own project's work, use `frank factory on` and `frank land <branch>`, or let the daemon's `task.autoLand` run it when a lane reports `READY`; that path needs no profile, green record or `tools/` folder.

A branch finish pushes nothing, not even the lane's own branch `frank/lane/<id>`, which stays on this machine. One exception today: an agent that was revived or resumed can still push its own branch; set `lanes.pushOnSettle` to `false` to stop that. Landing onto a branch that is checked out updates its files, and refuses rather than overwrite anything. Another machine keeps its own settings, except the role models and thinking levels sent with an agent placed there ([Who may set a model](#who-may-set-a-model)), and a timed job reads the settings of the machine it runs on.

An agent outside Frank drives the work with the lane commands:

```sh
frank lane spawn --write --task "..."
frank lane wait "$LANE"
frank lane show "$LANE" --report
frank land frank/lane/"$LANE"
```

`frank lane spawn --write` gives the lane its own worktree to edit in. `frank lane show <id> --report` prints its report. `frank land <branch>` lands the lane's branch.

A result-check lane (a verifier spawned with `result_check: true`) gets no MCP servers or tools and connects no `mcp.json` rows; its bundled extension tools and their hooks still load.

`frank mcp serve` offers the built-in tools (they follow the `[tools]` gate), the `prompt` tool, and three lane tools: `lane-start`, `lane-wait` and `lane-report`. It offers no land tool, so landing is the `frank land` command. `lane-start` starts a lane on the daemon.

## Provider lane caps

`providers.<name>.maxConcurrentLanes` ([settings.md](settings.md)) caps the lanes that are calling one provider at the same time. The daemon
takes the permit in the lane's turn, before the lane claims its row, so a lane over the cap keeps its id and waits. In
`frank lane list` its `action` column reads `queued: <provider> is at its maxConcurrentLanes cap` and its `state` column still reads `running`
(no state variant is added). The lane starts when another lane of that provider gives its permit back, and its `action` then reads `running`. The provider is the part of the model id before the first `/`.
A lane moved with `frank lane model` counts against the cap of the provider it was moved to, also when it waits for a permit at that moment.
A lane spawned with no `--model` has no provider known at this point and is not capped.

A lane gives its permit back while it is not calling the provider:

- while a blocking wait tool call runs (`wait`, `task` with `wait`, `hub` with op `wait`, `jobs` with action `wait`, `vibe_wait`), also when another tool such as `eval` makes the call;
- while it waits at the end of a turn for children or jobs;
- while a lane resumed after a daemon restart waits for a foreground command the restart cut.

It takes the permit back before its next model request. If the provider is full, it waits and its `action` shows the `queued:` text.
A lane queued for a permit, its first or one it takes back, does not read `stalled`: the `lanes.stallSecs` clock starts again
when the queue wait ends.
A lane in a provider retry wait does not read `stalled` either: its `lanes.stallSecs` clock starts when the delay the retry
named has passed.
A run takes its group permit (`task.maxConcurrency`) first, then the provider permit.
A changed `task.maxConcurrency` takes effect with the session's next spawn. A higher value starts waiting lanes at once; a lower one stops no running lane and starts none until fewer than the new limit run. A revived, resumed, reworked or moved lane, whoever asked for it, leaves a live group's limit as it is, also when it waited before it started; if the group is gone, it is made at the limit that request carries (for a lane the daemon revives or moves itself, the daemon's own).
A revive takes a place in the group of the lane it continues and waits there like a spawn, `frank lane revive` and `frank lane revive --batch` included; `--batch` answers only once each lane has started. The limit of the newest accepted spawn holds over a daemon restart, also when that spawn was cancelled.
One known limit: a compaction that runs right after a wait tool call, before the next request, is not counted against the cap.

Set a cap in the agent's `settings.toml` (global layer only, read when the daemon starts):

```toml
[providers.anthropic]
maxConcurrentLanes = 2
```

## A new job with no room waits

A new job (a `task` child or `frank lane spawn`, not a revive or a resume) that is short only of something that passes by itself is admitted and waits.
It has its lane id and row at once, `frank lane list` shows `running` with the reason in `action`, and the spawn's `placed` reads `placed=pending why=<reason>`.

| Short of | `action` |
| --- | --- |
| Disk under `gate.diskFloorGb` | `waits for disk: 23 of 25 GB` |
| A provider that is down (a reviewer or verifier parks instead) | `waits for provider <name>: it is down` |
| `lanes.maxTotal`, `lanes.rootReserve`, the parent's width or the stall guard's lane limit | `waits for a place: ...` |
| `lanes.cpuBudgetPercent` | `waits for cpu: ...` |
| Every place on a named or parent machine | `waits for <machine>: ...` |

A waiting lane holds no place, so it blocks no lane that has room. The daemon looks again every `lanes.refillRetryMs` and tries the placement anew each time, so a machine that has room by then takes the lane where its placement allows.
The brief is kept in `queued-lanes/<lane>.json`, so a restarted daemon goes on waiting. `frank lane cancel` ends the wait.

Everything else still fails at once: no such seat or model, no key, a paused daemon, a daily spend ceiling, a limit that admits no lane at all.
A `task` child that failed before its lane ran keeps its brief in the calling chat: `write agent://<name>` starts it again, with the message after the brief.

## A silent lane is ended

A local lane that stops making progress is ended once, through the same failure path as any failed lane, so `lanes.autoRevive` restarts it once on its own model. The sweep (`LaneRuntime::stuck_due`, `crates/frank-daemon/src/lanes/runtime/stall.rs`) runs on the daemon's idle tick, reads only in-memory counts, and ends a lane when all of these hold:

- it is `running`, is not a mirror (`remote` unset), and is in its own send (`Counts.sending`), not compacting;
- nothing is in flight: no tool call, no `task` wait, no child or background-job hold (`Counts.in_flight` is 0), no provider slot queue (`slot_queued`);
- its chat holds no running children or pending completions (`holding_children`), since a lane waiting on them is not stuck;
- it is not in a provider retry wait (`retry`, until its delay ends), and its model's provider does not hold a call in place for a probe (`Outages::holds_calls`, the dropped-network wait);
- it is not parked by an outage (`Outages::parked_ids`), and the daemon is not paused (`daemon pause` marker);
- its silence, from the newest of its last event, its retry's end, and its open model request's last chunk (or start), is longer than `max(lanes.stallSecs, httpIdleTimeoutMs / 1000)` seconds, counted from the wake when the machine slept.

The run is cancelled with its counts naming the reason, and the settle makes it `failed` with `stuck: no output for <n>s from an open model request to <model>`, or `stuck: no output for <n>s, nothing in flight since <last tool or event>`. Its uncommitted files stay in its worktree the way a failed lane's do. The restart is the existing one: a restart that fails again goes to the parent and the root as `failed again after one restart`. The end is off when `lanes.stallSecs` is 0 or `lanes.autoRevive` is off. Worker-process lanes (`lanes.workerProcess`) are not ended: the daemon does not count their tool calls, so a child silent through a long command cannot be told from a stuck one.

A parent's `task` wait reads the same open-request start (`inflight_since`) and activity on the lane row after `lanes.stallSecs`, so a helper thinking on an open model request is reported as thinking for a time and told to keep waiting rather than offered `frank lane cancel`. Only a lane with no sign of life, no open request, tool call or build-slot wait, names the cancel command.

## The wall cap

A lane whose seat or budget sets `wallSecs` is warned at 90 percent of it
(`crates/frank-tools-lanes/src/tools/task/budget.rs`, `grace_message`): "budget nearly spent at 90% of
wall time: commit what you have, push your branch and yield a hand-over that says what is done and
what is left". `lanes.budgetGraceSecs` (default 120) is the time it has after that, then the run is cut.

The tool-call cap and the price cap (`usdMicros`) are warned at 90 percent too, with the same text
and the axis named in place of `wall time`: `budget nearly spent at 90% of tool calls: commit what
you have, push your branch and yield a hand-over that says what is done and what is left`, and the
same with `cost`. Each of those two axes warns once per run, after a tool call other than `yield`
ends, so no warning is queued on a final text reply or on the yield. When both caps cross on one
call, the second warning follows the next tool call. Like any steer, a warning may interrupt the
rest of the running tool batch under `chat.interruptMode = immediate`. No grace time follows either
warning: the cap itself is unchanged, so the run is still cut at 100 percent. A lane run as a
`frank -p` worker process (`lanes.workerProcess`,
`crates/frank-daemon/src/lanes/worker_process.rs`) gets no warning, wall time included: the child
has no steering queue, and the daemon enforces only the wall cap
(`crates/frank-daemon/src/lanes/runtime/turn.rs` passes only `max_wall`), killing the child at the
wall cap.

At settle, before the worktree is retired, every live process that carries the lane's `LANE_PROCESS_OWNER=<lane>@<daemon scope>` mark, or both the lane's `FRANK_LANE_OWNER=<lane>` marker and the owning daemon's `FRANK_LANE_SCOPE=<daemon scope>` marker (the scope is the canonical agent dir path of the owning daemon; the lane's daemon sets all three), holds the lane's per-daemon owner-token file `<agent dir>/frank-lane-owners/<lane>` open, or descends from such a process in the same process-table snapshot is stopped (SIGTERM, then SIGKILL after the `bash.killGraceMs` grace), and the daemon log gets one line per stopped process: `lane <lane> stopped pid <pid> ppid <ppid> pgid <pgid> rule <env-marker | owner-token | lane-child>`. The line names the pid, its parent and group and the rule that matched; no command line or argument text is logged. This reaches a child that called `setsid` and left the lane's process group. The descendants (`rule lane-child`) are caught because a nested daemon a lane starts inherits the outer marker pair, while its inner lanes' job shells re-own their own token (`FRANK_LANE_OWNER=lane-1`, their own scoped owner file), so the outer marker pair and token do not match them. The lane's shells inherit the owner token on fd 63, which they keep across `exec` and `setsid`; it covers macOS, where Apple-signed binaries such as `/bin/sleep` hide their environment and so show no marker. Settle removes the token file when the process table was complete, even while a released `persist` service still holds it; after an incomplete table the file stays. A `bash` call with `pty: true` is the exception: its shell is spawned without the marker and without fd 63 — a `CommandBuilder` carrying only the call's own environment (`crates/frank-tools/src/bash/pty.rs`) — so a detached descendant of a pty call that leaves its group is found by none of these rules; what kills it is the `GroupGuard` on the pty session group, whose drop ends that group when the call ends, which a descendant that already left the group escapes. A process the lane did not start carries neither the marker nor the token and does not descend from a process that does, so it is never stopped, whatever its working directory — the repository or the worktree included. Another daemon's lane of the same name carries a different scope marker and token, so another daemon's settle never stops this daemon's lanes. Another lane's processes carry another marker and another token, so they are not touched, except where a nested daemon's inner lanes descend from a process the descendant rule reaches. The sweeping daemon and its ancestors are never signalled, even when they match a rule; the sweep also pulls in no descendant of the sweeping daemon by the descendant rule, though a descendant of one of its ancestors is still pulled in.

A completed write lane pushes its branch the same way, and its settle waits for that push. In a
repository with no `origin` remote (`git remote get-url origin` fails) no push was asked for: the
settle does not wait, and the result and the row say nothing about a push. A daemon reload or stop
during the wait finds the lane still `running`, so the next daemon resumes it and it runs another
turn; the finished turn's result is not recorded on the row yet. When the push
fails the lane stays `completed`, `push failed: <error>` follows its result, the row's error holds
the same line (`frank lane show`, its `--json`), and the daemon log gets
`lane <lane> branch push failed: <error>`. A failed or cancelled lane pushes without being waited
for, and its failure is only logged.

A lane cut at the cap does not lose its work. The settle commits whatever its worktree left
uncommitted, pushes its branch `frank/lane/<id>` to `origin` (`lanes.pushOnSettle`; a lane under approval
mode `project` does not push and its branch stays local, as the result says), waits for that
push so the result can name it, and ends `budget` with the first line

`ended on wall-time cap: wallSecs <secs>s; branch <branch> head <sha>`

so the next lane, or `frank lane revive`, continues from that head instead of from zero. A push that
failed appends `; push failed: <error>`. The lane's own text comes first in the result; the line is
the row's error and the last part of the task result a parent reads. The wall cap keeps this line of its own,
and its report is also in the lane's session, so `frank lane show <lane> --report` prints it.

## Raising a lane's budget

`frank lane budget LANE [KEY=N...] [--json]` prints a lane's caps beside what it has spent. With keys it sets
those caps and leaves the others (`LaneRuntime::set_budget`,
`crates/frank-daemon/src/lanes/runtime/accessors/lane_budget.rs`). The keys and their parser are those of
`frank lane spawn --budget`: `requests`, `inputTokens`, `outputTokens`, `usdMicros`, `wallSecs` and
`accountUsage`. To give a lane that ended in state `budget` more room and let it finish:

```sh
frank lane budget lane-12 usdMicros=8000000 wallSecs=14400
frank lane revive lane-12 'Carry on.'
```

- On a running lane the caps hold at once, and what the lane has spent so far counts against them. A lane that
  was already warned that its price or wall cap is nearly spent loses that warning when the cap is raised and is
  steered `budget raised: the earlier budget warning no longer applies, carry on with the task`; a
  warning it has not read yet is dropped instead. It is warned again near the new cap. A cap set below the spend ends the lane as the cap always does.
- On a stopped lane the caps are kept on its row for its next revive, by whoever revives it. The revived lane
  is a new lane, so it counts its own spend from zero against them. A cap that `frank lane budget` never set is
  chosen for the revive as before. A lane a later one already resumes is refused, naming that lane.
- A `requests` or `wallSecs` set this way replaces the seat's own limit, which a `--budget` at spawn can only
  tighten. Printed caps include the seat's limits. The tool-call cap (`maxToolCalls`) is the seat's and has no key.
- No cap can pass what the lanes above leave: the command is refused, naming the lane to raise first.
  `usdMicros=0` means no price cap of its own, as at spawn.
- An operator, the root and a lane above it may set a lane's caps. A lane may not set its own, nor those of a
  lane beside it. The daemon works out who runs `frank lane budget` from the calling process: a process under a
  command the daemon started for a lane is that lane, whatever its `FRANK_LANE_OWNER` says or whether it is
  set, and the lane the command names from its environment only narrows that. A service set to `persist` is
  still its lane's.
- Anyone may lower a cap the command allows them to set. A cap is raised only by a caller the daemon can tell:
  a process of a lane above, a shell of a root chat on this daemon, a process with a terminal of its own, or
  another machine's daemon (over its ssh forward or its token-gated TCP listener). A process that left its lane
  (`setsid`, a double fork) or a plain `ssh host 'frank lane budget ...'` (use `ssh -t`) has none of these
  and is refused.
- A child of the daemon raises only under a shell (`bash`, a service, `!`) the daemon knows was started outside
  any lane, or as a lane above. It cannot tell for an `eval` kernel, a tool server or a hook started outside
  a lane's task, or for a root chat's service started before a daemon restart or reload: a raise from these is
  refused. Such a service may still read and lower caps, and with a terminal may raise one after a stop and start,
  not after a reload or `frank daemon restart`. A lane the restart resumes
  adopts its shells and `persist` services again: they may still raise its child's cap, never its own or a
  parent's.
- Limits: the check stops a lane that uses its shells, not one that works to look like someone else under the
  same user. A lane that builds itself a terminal and leaves its lane (`tmux new -d`, `script`, `ssh -tt`)
  with its environment cleared, that has a new root chat (`frank daemon send --new`) raise the
  cap, that sends a `bash` command to `frank daemon rpc`, that forwards the socket through ssh, or reads the
  daemon token, passes.
- For a lane that runs on another machine the caps are also set there, and an older daemon there refuses.
  The other machine gets `usdMicros=0` as what the lanes above leave. The daemon there takes the caps as sent by
  this machine's daemon; it cannot check who asked here. A read-only lane run as a `frank -p` worker process
  keeps the wall cap it started with.
- A `requests` or `wallSecs` raised this way does not follow a lane that `frank lane move` takes to another
  machine: the moved lane starts with the seat's limits there and what is left of the wall time. Set it again
  on the new lane.
- `wallSecs` spent is counted from when the lane started; the wall timer counts from when its current run
  began, so after a daemon restart or a wake the lane ends later than the printed figure suggests.

`requests` spent is the count of model replies and is `-` once the daemon restarted; `accountUsage` spent is
always `-`.

## The hand-over of a tool-call, price or token cap

A lane ended by its tool-call, price or token cap hands its parent a result in this order: for a tool-call cap
the `BLOCKED maxToolCalls <n>` opener, then the lane's last text, then the `handover:` line, then
`The child spent its budget: ...`. The daemon builds the line from what it already holds, and no model request
is made after the cap. The line is one line:

```text
handover: branch <branch> head <sha>; uncommitted changes: <none | only in paths the settle does not save | saved as <wip branch> <commit> | saved on <wip branch> | not saved: <reason> | unknown>; unfinished steps: <a | b | none listed>
```

When the push fails, `; push failed: <error>` follows the head. When no push is attempted,
`; local only (no push attempted)` follows the head. A lane with no worktree of its own reads:

```text
handover: no branch (the lane had no worktree of its own); unfinished steps: ...
```

A read-only lane with its own detached worktree has no branch, and no push note is added:

```text
handover: no branch (the lane's worktree was read-only); uncommitted changes: <...>; unfinished steps: ...
```

`only in paths the settle does not save` means the save found nothing it keeps: the changes are Frank's own
`.frank/` files or untracked `target.partial.*` and `lanes.settleExclude` paths.

Uncommitted work is saved on `frank/wip/<id>`, and the lane branch does not move. The settle waits for the
push, so the result can name its outcome. The unfinished steps are the lane's pending and in-progress todo
items. A hand-in that opens `READY <sha>` settles completed, not failed, when its own reviewer and verifier both passed
that sha (the hold landing applies); its unticked items stay as the report it handed in lists them. Any other hand-in
with open items settles failed.

The row's error stays the spent message. `frank lane show <lane> --report` prints the same report as the
parent gets. A lane that still holds children gives its parent the line but writes no session report until its
last settle (a held `completed` lane's waiters are answered at the end of the hold, as above).

A lane that ends `budget` names its running helper children in its handover report. Each is written as `id (label)`, or `id` with no label, on one line: `running helpers handed to successor <id>: <helpers>` when the lane has a successor (a lane revived from it, `successor_anywhere`), or `running helpers told to save and finish: <helpers>` when it has none. With a successor the daemon re-parents those children to it at the settle; a successor lane that starts later adopts them when its chat is built (`adopt_helpers`, which takes the running children of the budget-ended lane it was revived from or that shares its transcript). Without a successor the daemon steers each running helper that has a live chat to save its work and finish. Nothing is cancelled, and settled children stay where they are (`crates/frank-daemon/src/lanes/runtime/turn.rs`, `crates/frank-tools-lanes/src/tools/task/budget.rs`).

## The usdMicros cap

A child's `usdMicros` cap is the parent's cap minus the spend of that parent's whole subtree (the
parent and every descendant the daemon holds a row for, in the roster or the archive), clamped at
each ancestor. A descendant that has settled still counts, and so does the spend a running placed
lane's machine reports on each poll. A child whose ancestors have spent their cap is refused at
admission, with a message naming the ancestor lane, its subtree spend and its cap, and no lane is
created (`child_budget_and_spent` in `crates/frank-daemon/src/orch/tree_budget.rs`, read in
`reserve_admission` in `crates/frank-daemon/src/lanes/runtime/spawn.rs`). A paused or failed lane
whose ancestor's subtree has spent that ancestor's cap is likewise not revived: `spawn_revive`
(`crates/frank-daemon/src/lanes/runtime/revival.rs`) reads `spent_usd_ancestor`, returns
`Unrevivable` and the lane leaves the revive queue instead of blocking it. A child under an ancestor
with money left still starts with its cap clamped to that ancestor's remaining allowance. A running
lane whose own spend reaches its cap is cancelled on the event that brings it there: `capped_spend`
(`crates/frank-daemon/src/lanes/runtime/spend.rs`) is applied by `on_lane_event`
(`crates/frank-daemon/src/lanes/runtime/events.rs`) after the event's spend is put on the row. At 90
percent of that cap the lane is warned first: once its row's `cost_micros` reaches 90 percent of
`max_usd_micros`, `on_lane_event` steers it the same hand-over text with `cost` named in place of
`wall time`, once per run after a tool call ends. No grace time follows: the cap is unchanged, so
the lane is still cancelled at 100 percent. A request that names no cap takes
`lanes.defaultBudget` when that is nonzero (`spawn.rs`). A daemon restart, reload or stop with lanes running
hands them over without a settle, and stores each running local lane's tokens and price as it does
(`persist_running_rows`), so the row and the cap carry on from them; a crash or forced exit does not store them.
The next daemon also raises each running local lane's tokens and price to its session transcript's totals before
resuming or settling it, so a reply that lands after the row was stored, or before a crash, is counted. Only the
replies written since the lane was admitted count, since a revive continues its predecessor's session file.
Compaction and summary calls are not in either figure.

## Who may set a model

`frank lane spawn` resolves the model for a lane in this order: `--model` when named, else a `--model-for` / tree model grant for the seat, else, in a tree another machine placed here, the model that machine sent for the seat, else the `[models]` row of `--profile NAME` (else the active setup) for the seat or its playbook, else the seat's own model row (`[modelRoles]` when the role names a model as `@alias`). A profile that names no model for the seat leaves it on its role default.

Only the root chat chooses a model for a `task` call; a lane never does. The root may set `model`,
`models`, `effort`, `preset`, `profile` or `reviewers` on a `task` item and those fields take effect. `models` maps
seat names to model ids: the model each seat's children and descendants run on for the tree, like
`frank lane spawn --model-for`. A lane whose `task` call sets any of them is refused, one line per item,
naming the field and the seat it would have launched, and saying the lane runs on the root's grant for
the seat, else that seat's own model row. `preset` counts because a `[task.presets]` entry can carry a
model, and `profile` counts because a setup carries models and efforts (see [Named setups](configuration.md#named-setups)). Without a grant, a lane's model comes from its seat's `[modelRoles]` row, so a lane cannot pick a
model for itself or for the children it spawns; when a specific model is wanted, the root sets it on
the call. A lane placed on another machine carries the tree's model grants: `remote.rs`'s `attach_remote` sends the reserved row's `model_grants` (the request's over those of its ancestors, whose rows that machine does not have), so its descendants run on the same grants. With no grants the wire sends none, and its descendants use the role models sent with the lane (below). `revive` takes none of those six fields from its caller, so reviving a child does not change
its model either. The check uses `Subagents::lands_children`
(`crates/frank-tools-lanes/src/tools/task/subagents.rs#Subagents`), which the runtime sets from `lane.is_none()`
in `crates/frank-runtime/src/runtime/build.rs#tool_surface` and `crates/frank-runtime/src/runtime/chat.rs#new_subagents`, so
it is true only for the root chat.

An agent placed on another machine uses the placing machine's role models and thinking levels. At placement the
placing machine resolves every role's model chain and thinking level, under the same project and setup a local agent would get, and
sends them with the agent. On the other machine they win over its own role settings, for that agent and every
helper under it, also after a daemon restart or a revive there. One case differs: when every model in the list
sent for an agent is at a provider that is switched off on that machine, and no model was named for the agent,
it starts on that machine's own models for its seat. The sent list is kept, so it counts again at the agent's
next start after `frank provider on`. A model or thinking level named in a brief
still wins, and so does a model grant for the model. A change in the Roles tab applies to the next
placement, not to a tree already placed, and needs no `frank host update`. Role texts, tools and skills still
come from the agent folder copied to that machine, and accounts and other settings work as before. A machine
too old to know the field also works as before: the placed agent gets its own model chain, and its thinking
level and its helpers' models and levels come from that machine's role settings. A model that machine has no
row or login for goes through the relay (see [When a placed spawn is refused](#when-a-placed-spawn-is-refused)).

A lane may relay a model, but never invent one. A lane may pass on a model id its own brief names, on
its `reviewers:` line (when that line is unmarked; see below) or otherwise, by setting `model` on an
item to that id. `models`, `effort`, `preset`, `reviewers: []` and an invented id stay refused. The gate
reads the whole text the child receives — the brief's own rendering, the `repo:` and `deliverable:` lines
`start_child` appends, and the `delegable:` scope from the item's `solutionSpace` — so whatever route a
lane takes to write an unmarked `reviewers:` line or a `Workers:` model binding into a brief it passes
down is refused, because that line would choose the model of the children it spawns. A panel line that
ends with the default marker below is not a chosen list and is not refused.

A reviewer-seat item that names no model instead takes the next relayed panel member not yet used on
the head its brief names, at spawn (`next_panel_member` in
`crates/frank-tools-lanes/src/tools/task/params.rs`, applied in
`crates/frank-tools-lanes/src/tools/task/spawn.rs`): the member's `@level`, when its relayed entry
carries one, becomes the item's `effort`, and the item's model is the bare id. Used means a completed
sibling of the same seat under the same parent already gave a PASS, FAIL or BLOCKED verdict on that
head (`panel_models_used` in `crates/frank-tools-lanes/src/tools/task/brief_check.rs`), or an earlier
sibling in the same call took that model, or any reviewer item of the call names it. A member whose
provider the daemon has down, or `disabledProviders` switches off, is skipped; the provider is read
from the member's catalog row, so an id written without its provider is checked too (`member_down` in
`panel_bind.rs`). When every relayed member is used or down, the item keeps no model and its seat's own model
rows and fallbacks decide, so the spawn is refused with `provider <p> is down: no lane is admitted on
it until a probe answers` only when no row of the seat is on an up provider. A reviewer seat answers
the `task` call before admission, so the refusal shows on the reviewer's lane, which fails with
`provider <p> is down: lane paused until it answers` (see `A reviewer refused while its provider is
down parks, not fails` below). The assignment runs only when the parent's brief
relays a panel and `task.allowModelOverride` is on, so a unit's two reviewers on one head run on two
different models instead of twice on the seat row's model.

Every `panel for <seat>:` line and every `reviewers:` line `start_child` writes from `task.panels` ends
with the marker sentence `(task.panels default: leave model and effort blank; Frank binds the current
panel.)` (`DEFAULT_PANEL_MARKER` in `crates/frank-tools-lanes/src/tools/task/panel_bind.rs`); a
`reviewers:` line built from a root item's (or its preset's) `reviewers` list, or from an unmarked list the
parent's brief carried, is left unmarked. A lane whose own panel is the default chooses nothing: its item's
`reviewers` list is checked, then dropped, and the child gets the current panel on a marked line. A lane whose brief carries the marker follows the current review-seat panel
(`task.panels.<seat>`): an item that leaves `model`, `effort` or `reviewers` blank binds the current
panel, an id copied from the marked line that the current panel no longer lists is dropped from the
item's `model` and its matching `effort`, so is one whose member's provider is down or switched off
(the item then binds like a blank one), and an item `reviewers` list holding only ids from the marked
line and the current panel is cleared so the current panel binds. An unmarked line is a chosen list and
still wins: a list the root gave on a `task` item is relayed to the children that lane spawns, while a
marked panel line is passed down without refusal.

A verifier brief with the line `surface: visual` launches on the first model in its seat chain whose catalog row takes image input: a text-only row is skipped. A seat chain with no image model still spawns the lane on the chain's first model, and the brief gets one line saying no image-capable model was in the chain; the verifier then reports BLOCKED.

## Switching a running lane's model

`frank lane model LANE MODEL [--effort LEVEL] [--json]` switches a lane to another model, at any provider, and
thinking level, without cancelling it (`LaneRuntime::set_model`, `crates/frank-daemon/src/lanes/runtime/control.rs`).
A request already streaming finishes on the old model; the lane's next request goes to the new one, with the
conversation so far. A lane whose serving provider is switched off mid-run (`frank provider off`) moves at its next request, tool-loop request or retry, to a usable model of its route with the conversation kept, rather than send to that provider (`Chat::move_off_serving`, `crates/frank-runtime/src/runtime/chat.rs`). A lane that waits for a slot starts on the new model, and one that waits for its children
makes its next call on it. A lane paused on a provider outage, or on a provider that is switched off, is
revived on the new model at once when that model is at another provider; as with every such revive it goes on
under a new lane id. A lane placed on another machine that has not been sent yet starts there on the new model.
Once it is sent, the refusal names the machine to make the change on; `frank provider off` runs on that machine
too, and [moves its lanes there](cli-subcommands.md#provider-off-and-provider-on-on-the-other-machines).
The daemon refuses, changing nothing, an unknown model id, a lane that has ended, and an
`--effort` level the model does not offer (the refusal lists the levels it does). Without `--effort` the lane keeps its level,
clamped to the new model. The switch first writes the lane row's `model`, `thinking` and the model its
resume, wake and revival launch with, in one row write, then switches the live chat, so a daemon that dies
between the two resumes the lane on the new model. Asking for the model and level the lane already runs
changes nothing. The command prints the lane's row, which `frank lane list --json` shows too.
A pick that changes the model ends the lane's [stepping](#stepping-down-to-a-cheaper-model) and restores
its outage wait.

Every model or account move a route makes is written to the session when it happens, not when the run
ends: a move made by a pick is written before the request on the new model leaves, a refused move is
written when the failure is reported, and a return to the primary is written with a cause starting
`restored:`. Each move also logs one `daemon.log` line,
`frank: <owner>: model swap <from> -> <to>: <cause>`, where `<owner>` is `lane <lane>` or
`chat <session id>` and each side is `provider/id` plus `@account` when an account is drawn from. A
refused move writes no session row and logs `frank: <owner>: model kept <provider/id>: <cause>`
instead; a held primary logs that same `model kept` form once per episode as
`model kept <provider/id>: primary <provider/id> still held: <reasons>`. A manual `frank lane model`
swap logs `frank: lane <lane>: model swap <from> -> <to>: manual swap`. A move made by the summary of a
manual `/compact`, `/handoff` or `/tree` is written with the next request. A summary that runs on its own
model (`compaction.summaryModel`, `compaction.laneSummaryModel`) has its own route, whose moves are not recorded.

A running lane also takes its seat's fallback list and level at its next model request, when either changes,
whether or not the first model changed. Its model and account stay as they are; the list decides only what
comes after a failure. A lane on a named model (`launchModel`) or carrying a chain is left as it is.

A running lane also follows its seat when the seat's `[modelRoles]` row resolves to a different catalog
row. An unpinned lane of that seat running on this machine moves to the new model at its next model
request (`follow_seats` in `crates/frank-daemon/src/lanes/runtime/accessors/seat_follow.rs`); the daemon
notices the edit on its seat-refresh tick (`daemon.seatRefreshMs`, default 1000 ms, with the input stamp
cached for `daemon.generationStampTtlMs`, default 2000 ms), so within a few seconds. The lane row's
`model` and the live chat both move, and the seat's thinking level follows when the lane was still on
the old seat level. Each seat change logs one `daemon.log` line,
`frank-daemon: setting modelRoles.<seat>: <old> -> <new>: moved <lane>[, <lane>...]` (`moved none` when
no lane moved); a lane that moves on a later tick logs
`frank-daemon: setting modelRoles.<seat>: <from> -> <to>: moved <lane>`, and a switch the chat refuses
logs `frank-daemon: setting modelRoles.<seat>: <lane> not moved to <new>: <error>`.

The daemon enrols a lane only when its row's `model` is the seat's old model, it is running on this
machine, it carries no `launchModel` (its spawn named no model and no `frank lane model` pick pinned it;
a root item `model`, `--model` or a `--model-for` grant pins it too), and its carried `chain` is empty.
A lane that has replies from one provider falls back to a later model of its route at another provider too, and
keeps its conversation. A return to an earlier model, the way back to the first, stays on the provider of the
lane's last kept reply, so a lane does not bounce between providers.
These limits hold: a pinned lane stays on its model; a switch the chat refuses is tried once per seat change;
a placed lane, a helper in a tree placed with
its role models, and a lane carrying a chain do not move; a lane already on a fallback or step-down model when the seat row changes is not enrolled, and an
enrolled lane whose chat is serving a fallback or step-down model waits until it serves the old seat
model again, so a step-down lane that steps up to the old seat model then moves; a moved lane's live
route becomes the new model alone and loses the seat's other model rows as fallbacks (a resume resolves
the seat's rows again); and a `modelRoles` edit made only in another project's `settings.toml` is not
noticed, because the daemon reads `modelRoles` from its own generation.

A lane in a tree placed with its role models keeps them when it is revived, whatever either machine's role
settings say by then. Any other lane carrying a chain, such as one an older machine placed, takes a removal
when it is revived. As the lane starts,
its row records which carried rows the seat names on the machine running it. The automatic revive on a
provider failure, and the revive of an outage-paused lane, drop each recorded row that the seat no longer
names there. A carried row this machine's seat never named stays, and a row written by an older daemon
has no record, so its whole chain stays. When the automatic revive finds no other row left, the lane
stays failed; a paused lane whose chain is left empty starts on this machine's seat rows. A lane whose
spawn named its model keeps it. Nothing sends the placing machine's later settings to the machine running
the lane, so a model removed only on the placing machine is still in play there. A restart resume keeps
the carried chain as stored.

`frank lane revive LANE TEXT` starts the new lane on the model and thinking level the settled lane ran on,
from its row; `--model ID` and `--effort LEVEL` override them. The model a revive carries is the one the
settled lane's spawn named (its launch model, carried on the row as `launchModel`), not whatever a later
fallback turn left as the lane's current model. When no spawn named a model, a task-tool revive prefers
the model the settled run ended on as the head of the new lane's fallback chain (not as a pinned model,
so provider fallback still applies), and a paused lane whose queued provider-fallback revive already chose
its model keeps that choice (in both cases, not when that model is the step-down model the lane ended on: see
[Stepping down to a cheaper model](#stepping-down-to-a-cheaper-model)); otherwise the new lane resolves its seat's chain again, from the role models sent with its tree when it has them. The daemon's auto-revive restarts a lane that settles
failed once, on the model it ran on, and on a fallback model only when that model is at another provider and answered the lane last (`lanes.autoRevive`; the rules are in the settings reference). A restart the admission refuses joins the revive queue on that model. A failed `task` child is restarted too, on the model it ran on and with its agent identity; a later message to it goes to the newest lane of that child. Repeating a revive is refused, because the
settled lane's session already resumes in the lane the first one started (`<successor> already resumes this session`). `frank lane list` leaves out such a superseded row, so a restarted helper is one row there; `--json` still lists it and `frank lane show` answers for it. An operator may revive a settled child whose parent has settled: the new lane keeps the parent link and the depth its row stores. An in-place revive by `frank lane revive --batch` (it continues each restart-stopped lane under its own id; a single `frank lane revive LANE TEXT` starts a new lane id instead) of a `task` child also appends a fresh run's `Start` to its parent's children ledger, `agents.jsonl` in the folder named after the parent's session file (the parent is a lane's session, or the chat's session). A loaded parent chat re-reads that ledger at once to follow the revived lane again. The revived run's result then reaches the parent once as a task result, also when the parent is a lane or its chat was closed and reopened later.

A revive takes the settled lane's session file from the daemon's idle chat on it (left by `frank --session ID`
after its client quit). While a client has that session open, its turn still runs, or it still waits for a background job or task child, the revive is refused: `frank lane revive` returns the reason, and an auto-revive on a provider outage stays queued without stalling the lanes behind it.

A revive is also refused in these cases:

- The session holds queued messages. They stay on the session. Open it with `frank --session ID`, send or remove them, quit that client, then revive the lane. Nothing queued is ever sent into the revived lane.
- The session still owes a turn or a child result from a daemon restart. Open it, quit that client, then revive the lane.
- A client is opening the session file. Quit that client, then revive the lane.

## Stepping down to a cheaper model

`task.stepDown` names a cheaper model per seat, in user settings only: a lane can write its project's settings
file, so a project layer cannot set it. A root chat can also name one for one tree, with an item's
`models: {"stepDown:<seat>": "<model>"}`; it wins over the setting, and a lane's own item cannot set it.
A lane of a seat named either way starts on that model when its spawn named no model. An item `model`, a preset
model, a root `models` grant under the plain `<seat>` key or `frank lane model` wins, and the lane does not
step. A revive or rework of a lane that ended on its cheaper model starts on the seat's own model and steps from
there; other revives that carry a model or a chain do not step. A lane placed on another machine does not step
either. A helper in a placed tree steps down only by a `stepDown:<seat>` grant the tree carries, from the model
sent for its seat. A change to `task.stepDown` applies to the next lane that starts; a running lane keeps the
step-down model it started with (a running lane still follows a change to its seat's `modelRoles` row;
see [Switching a running lane's model](#switching-a-running-lanes-model)).

The lane steps up to its seat's own model on any of these:

- a provider error or any failed turn on the cheaper model (on that model the lane does not wait out a
  network outage);
- a turn that ends without a `yield` after its nudges;
- a `yield` refused for good;
- a `BLOCKED` yield;
- `task.stepUpToolErrors` failed tool calls in a row;
- a `FAIL` or `FINDINGS` verdict from a review child of the lane;
- a review refusal at landing (the rework round starts on the seat's own model).

A send that started on the cheaper model took no outage wait. If it fails after a manual `frank lane model`
pick or after a step up during the send, it is repeated once, with the outage wait.

The lane keeps its session and gets one message to carry on. It tries the cheaper model again after
`task.stepDownCleanTurns` clean model turns or a `PASS` review, at most `task.stepDownReturns` times. A step
never pins the lane row: a resume after a daemon restart carries on with the model the row names. A lane resumed, woken, revived or reworked keeps the setup (profile) its row stores, so a revived lane runs on the setup it started on (a row with none runs on the `activeProfile`; a stored name that no longer exists falls back to `default` with a warning). The launch `context` is not stored on the row: it survives only while the stored prompt is reused, so a prompt rebuilt after that (for example, on a different model) loses it.
`frank lane list --json` shows the model the lane is on in `model`, and a running lane's step in `step`:
`down` on the cheaper model, `up` on the seat's own. A lane that does not step has no `step` key: no step-down
model applies to it, or `frank lane model` picked its model. The side panel's Agents and Lanes tabs draw the step
as a mark before the running lane's model, `↓` for `down` and `↑` for `up`, and no mark for a lane without a step.

Each swap, and each refused swap, is one `daemon.log` line:

```
frank: lane <lane>: model swap <from> -> <to>: step down: <reason>
frank: lane <lane>: model swap <from> -> <to>: step up: <reason>
frank: lane <lane>: model kept <on>: step down to <to> refused: <why>
frank: lane <lane>: model kept <on>: step up to <to> refused: <why>
```

Each turn and summary call of a stepping lane also names its step in its `call` row (see the
data catalog): `hop` is 1 on the cheaper model and 0 on the seat's own model, and `chain` is the
id of the seat's own model on both. On those two models the step takes the `hop` column, so the row does not hold
the provider fallback index; that stays in the session's `model_change` entries. A call on any other model, and
every call of a lane that does not step, keeps the fallback chain and its index.

## Moving a lane to another machine

Setting up a second machine is in [machines.md](machines.md). `frank lane move LANE MACHINE [--json]` stops a running lane here and continues it on MACHINE as a new
lane, linked by `revived_from`. The new lane starts from the old lane's last commit with the original
brief, a short note and its last reply. The conversation is not carried; the `--report-to` target is. The budget left carries over, except the request cap, which starts again. The command prints the
new lane's row. The old lane reads `cancelled` with the error `moved to MACHINE as LANE`, and
`frank lane wait` on it follows to the new lane and exits with that lane's status.

These are refused before the lane is stopped, so it keeps running:

- an unknown lane, a background job, or a lane that is not running;
- a lane another session owns (only for a caller that names its session; the CLI names none);
- a lane still being placed or moved, or queued to resume after a restart;
- a lane already on another machine, or a MACHINE that is this one;
- a lane that shares its parent's checkout or has no worktree of its own;
- a lane with running children, a detached HEAD, uncommitted work (untracked files count), a git state
  that cannot be read, or no saved brief;
- an unknown, full or unanswering machine (`remote.fallbackLocal` does not keep the move here), a
  different build there, or no credential there;
- no room for one more lane for the moment of the handover: a pause, the lane cap, CPU or daily spend.

If the lane writes files while it is being stopped, they are saved on `frank/wip/OWNER`, where OWNER is
the lane whose worktree it runs in (its own id, or the origin of a revived lane), the new lane starts
from that commit and the command warns. If those last changes cannot be saved, or the machine answers a
refusal after the stop, the lane continues here under a new id. If the machine does not confirm the
start, nothing is restarted: check that machine for the new lane, and if it does not run there use
`frank lane revive LANE`.

## A cancel the daemon did not answer

A `task` call that is cancelled (Ctrl-C on `frank -p`, for one) asks the daemon to cancel its lane. If this machine's daemon does not answer (it is stopped, or silent), the client keeps the cancel as `owed-cancels/<lane>@<pid>.json` in the daemon directory (the lane, the asking session and the time of the ask), asks once more, and writes `frank: lane <id> will be cancelled at the next daemon start: <why>` to stderr. A cancel the daemon answers, with yes or a refusal, leaves no file.

At its next start the daemon applies each file before it resumes or settles any lane, with the owner check of a live cancel (another session's lane is refused), and removes the file once the rows are stored. A file whose lane was admitted after the ask is dropped, since only the id is the same. A file that cannot be read is named in `daemon.log` and left where it is; the start goes on. A cancel for a lane on another machine's daemon is not kept, and `frank lane cancel` still needs a running daemon.

## Queued resumes after a restart

A daemon restart keeps a running lane's `--report-to` target, whether the lane runs here or on another
machine. A session target that can no longer take the report falls back to the lane's usual owner, as it
does without a restart. A placed lane already marked lost as `unreachable` has settled, so after a
restart its late result goes to the usual owner.

A lane still waiting for a slot (`task.maxConcurrency` or `providers.<name>.maxConcurrentLanes`) has a row and a folder but no session. The daemon writes its brief to `queued-lanes/<lane>.json` in the agent directory when it queues it, and the next start runs it again from that file, under the same id, seat, model and budget, in the order the lanes were queued. A lane that ran before the restart takes its group slot first. A lane placed on another machine whose spawn was never sent starts the same way, and still runs here under its id, on the original untranslated brief and context, when `remote.autoPlace` picked that machine and it does not take the lane; with no saved start, or on a start that runs no lanes, it ends `failed` and its parent is told. One whose spawn may have reached the machine repeats it under its key. A restored placed lane reads its machine's ssh target from the current `[machines]` settings; a machine no longer configured counts as not taking the lane, so a lane sent to it by name settles with that reason, and a lane already written off as unreachable is not started. A queued lane that a paused, `--safe` or disk-short start cannot run is settled. The file is readable only by its owner and is written without a file sync, so a power loss can cost a queued lane its restart. It is deleted when the lane settles, and a start deletes any a crash left behind.

A completed lane that was held for a child that still runs after the start is held again: the child's row is the record. Such a child is one the restart resumes, or one on another machine, also one whose spawn had not reached it yet (a safe start, or one under the disk floor, holds no lane for a child on another machine). A lane that a later lane goes on with (`frank lane revive`) is not held again. It has no chat until a wake builds one on its saved session. Mail (a `hub send`, `frank msg`, a report another lane mails it) wakes it, and so does, once no descendant runs, a child in its session's children ledger that ended and whose result never reached it: the rebuilt chat reads that child back and gets its result once. A result reached it when the ledger holds its `delivered` line, or, for a ledger written before that line existed, when the session holds an envelope for each of the child's runs. The daemon reads the ledger off its loop, once when the hold begins and again after a descendant has run, so an idle hold reads nothing. A wake that must check the lane's worktree out again does that off the daemon loop, `frank lane send` is refused while it runs, and a checkout that is refused is tried once: the lane is not woken. A send that itself starts the wake checks the worktree out on the loop. A `task` child mails nothing, since that would deliver its result a second time. In a tree of three levels, the middle lane wakes and settles first, and the top lane then reads its report back the same way; a middle lane that cannot be resumed (its worktree and its branch are both gone) is noted `not woken:`, and the top lane is still held and reads that lane's end from its ledger. A follower of a hold that ends with no wake, a cancel included, gets the lane's full report from its session file. A lane that had its own worktree wakes only in it: a gone worktree is checked out again, from the branch for a write lane and detached at its start commit for a read-only lane, and when that fails the lane is not woken, its row and `daemon.log` say `not woken:` with the reason, and the hold ends. Its mail stays unread. A shared or in-place lane wakes in the checkout. The hold ends when no descendant runs, no mail waits and no child result is owed. A lane that was cancelled or failed is not held again, and a paused, safe or disk-floor start resumes no child, so it holds none.

A lane the daemon restart left running is queued to resume, and it reads `running` before it launches. While it waits in the queue it has no live entry, so it cannot be followed yet. A reader that asks for it (a parent's `task` call, for one) waits for the lane to launch; it is not reported as an ended or failed lane. The wait ends when the lane launches, or when its resume settles it, whichever comes first. While a handover holds the stop, queued lanes are not launched; if the handover is refused, the remaining queued lanes launch in their old order at the same pace; a successful handover passes them to the next daemon and a daemon stop launches none. A resumed lane makes its first request at once, unless the restart cut a foreground command or a wait. It waits for the command, and a message sent meanwhile waits while that command finishes. It runs the wait again under the same call id, and a message sent meanwhile ends it. At the end of the resumed turn the lane holds for the jobs that survived the restart, bounded by `lanes.yieldJobWaitSecs` when nonzero, so they still deliver their output instead of being stopped at run end. A seat without `yield` holds only for those jobs: a new job it starts does not hold it. A seat with `yield` also waits for its other jobs, as in any turn. After a turn that ended well, a message sent during that hold starts the lane's next turn. If the resumed turn ends in a send error, a stop error or a spent budget, the surviving jobs still finish and their output is recorded in the transcript with no further model request; the lane then ends with the same state and error, and `frank lane cancel` ends that wait at once. A message sent during that wait is refused with `lane <id> is not running`, as for any lane whose turn failed or whose budget is spent. With a spent budget the wait can outlast the lane's wall cap by up to `lanes.yieldJobWaitSecs` (no bound when it is 0). A revived or reworked lane that was not restarted is not affected.

A `frank lane spawn --report-to` target is kept on the lane's row, so a lane resumed, woken or revived after a restart reports to the same file or session. A lane continuing another (`frank lane revive`, an automatic revive, a rework, `frank lane move`) takes its source's target; a `task` tool revive reports to its new caller. A row an older daemon wrote has no target.

A `--report-to` file gets one JSON line (`lane`, `from`, `to`, `text`, `at`) each time the lane settles, however it ends: completed, failed, budget, cancelled (queued, running or moved), stopped by a restart, or not resumed. `text` is the report the settle posts; a lane that posts none has its state and reason, as in `cancelled: <reason>`. A wake run that only keeps the report already written adds no line. A lane that a restart stops and someone later revives settles twice, so the file gets two lines. A session target is mailed only the reports the lane posts, so a cancel, a restart stop or a give-up sends it nothing.

After a resume, a parent's first `agent://<id>` read of a child whose lane already ended returns the child's report; a child still running is still refused. A read of an id the session holds no child under names `frank lane list` and `frank lane show <lane> --report`.

A rebuilt chat takes every child id in its children ledger as used, so a `task` item that reuses a child's name starts a new lane under the next free id (`Name-2`) and never returns an earlier run's result. A `task` call that spawns and that the restart cut is not run again; it is answered as aborted. A `task` call with `wait` is run again and returns what its children report.

A running lane on this machine holds its session file from its lane row, so an open that names that session is refused with `session file is held by lane <lane>; refusing a second chat` while the lane is queued and while its chat is being built, as it is once the chat exists. A lane that has ended no longer holds it. The daemon refuses the same way a `--session-id` open and a stored root's open of that session. An interactive `--session-id` open, or a stored root's open, in a project whose interactive chat is live joins that chat before the lane check, so it is not refused and never touches the lane's file. A headless `frank -p --session ID` or `frank -p --session-id ID` opens the file in the CLI process, and while a lane is queued the daemon holds its transcript's write lease, so such a `-p` is refused with `session is already being written`. The daemon keeps the lease until the lane's chat holds it, and releases it when its resume fails before the chat is built, or at once when the lane is cancelled. If another process already holds the lease when the lane is queued, and still holds it when the lane launches, the lane cannot open the file and ends failed with that reason.

A top-level lane the restart stops with no handover records its settle cause in the archive's `lane_facts` as `restart_killed`. A parked lane that its client cancels records `cancelled`. Both use the settle-facts writer every other top-level settle uses. A restart casualty that cannot continue (`settle_lane` when the row is not revivable, and `give_up`) stops its lane processes on its own thread, while a revivable casualty keeps its running background jobs so `frank lane revive` re-adopts them (as `daemon.restartResumeMax` in `docs/settings.md` says). A restart also removes the owner-token files (`<agent dir>/frank-lane-owners/<lane>`) of ended lanes that no live process holds, and signals nothing; a token that a live process still holds stays.

A write lane whose worktree is not under the current `lanes.workspaceDir` resumes in the `<root>/<lane id>/wt` directory of a root whose worktree the repository's git worktree registry (read from disk) names, uncommitted files included. This applies to a restart's resume, `frank lane revive <id>`, `frank lane revive --batch` and the wake of a held lane. New lanes use the current root. A child spawned with its cwd in a lane worktree under an old root starts at that lane's HEAD, not the remote's default branch, and its own worktree is made under the current root. A failed, cancelled or out-of-budget lane whose worktree sits under an old root reads `revivable` in its lane row, as one under the current root does. A worktree that is truly gone is checked out again from its branch under the current root; a restart's resume checks out the gone worktrees of a batch off the daemon loop before it launches them, while `frank lane revive --batch` still checks out on the daemon loop. Every `git worktree add` the daemon runs, for a new lane and for a gone worktree checked out again, disables repository hooks (`-c core.hooksPath=/dev/null`) and fsmonitor (`-c core.fsmonitor=false`), so a repository's `post-checkout` hook does not run. When git refuses because the branch is checked out at a path that is not a lane directory, the lane settles failed and its `error` holds git's whole stderr, on one line. Settled lane directories under an old root are still not cleaned up by the start sweep, which scans the current root only.

## A lane's shared context

The `context` a `task` call shares with its children is each child's `§ Context` prompt section. The daemon that admits a lane writes it to `daemon/context/<lane id>`, owner-only, and hands it to every later build of the lane's chat: a restart's resume, the wake of a held lane, and, under a new lane id, a revive or a move to another machine. A revive that brings its own context keeps that one. It is not a column of `lanes.tsv`, so the roster file and the lane lists a panel receives do not grow with it, and an older daemon ignores the directory. A lane on another machine gets the context with its spawn, and that machine's daemon keeps it for its own resumes.

A lane admitted before the daemon kept the context has none, and resumes and revives without the section. It is not read back from the session file: the stored system prompt marks where `§ Context` starts and not where it ends.

## Lane scripts

A lane's `bash` calls run in the foreground: a lane's effective `bash.asyncThresholdSecs` is `0` whatever the settings say, because a lane's run end stops every job still running (`crates/frank-daemon/src/lanes/runtime/turn.rs`). The chat keeps the setting. The override is in `Setup::definitions` (`crates/frank-runtime/src/runtime/setup.rs`), keyed on the lane's write gate.

Background processes: when a lane settles for good (it holds no children), the daemon stops every process the lane started, but never itself or its ancestors, and never a `persist` service: its process group, and whatever it started that is still its child, keep running ([tools.md](tools.md#process-urls)). `frank lane services` lists such a service as `<lane>/<name>`, and `frank lane services --stop <lane>/<name>` stops it. With `daemon.lanesDir` set, both commands ask the lane daemon and the root daemon ([cli-subcommands.md](cli-subcommands.md)). A `session` service ends here. A process belongs to the lane when its environment holds the lane's `LANE_PROCESS_OWNER=<lane>@<daemon scope>` mark, or both the lane's `FRANK_LANE_OWNER=<lane>` marker and the owning daemon's `FRANK_LANE_SCOPE=<daemon scope>` marker (the lane's daemon sets all three; `env-marker` is either of the two). `LANE_PROCESS_OWNER` has no `FRANK_` prefix on purpose: test scripts drop every `FRANK_` variable so the `frank` they start does not speak for the lane, and a process that also closed the owner token and detached (a detached tmux) would otherwise outlive its lane. A process meant to outlive its lane must remove `LANE_PROCESS_OWNER` as well as the two `FRANK_LANE_` markers, and close the owner token (descriptor 63), as the disk-clean watcher of `tools/build-slot.sh` does. On macOS the mark is read like the two markers, from `KERN_PROCARGS2`, so an Apple-signed system binary such as `/bin/sleep` hides it. A process also belongs when it holds the lane's per-daemon owner token open, or it descends from such a process in the same process-table snapshot; the marker is paired with the owning daemon's scope marker and the owner token is per-daemon, so another daemon's settle never stops this daemon's lanes; matching never uses the process name or path, and a process started outside the lane is never signalled. The daemon sends SIGTERM, then SIGKILL to any still alive after `bash.killGraceMs`. Background jobs stopped at run end are named in the lane report.

A lane whose tree was launched by a chat session's `task` call has `FRANK_ROOT_SESSION` in its shell, set to that session's id (nested lanes get the same id), on first start and on every resume, revive or wake; it is unset when no session requested the lane (e.g. `frank lane spawn`) or an ancestor's row is gone from both the roster and `lanes-archive.tsv`, and a lane placed on another machine does not get it.

The scripts under `tests/lanes/` each run a scratch daemon through `tools/verify-kit.sh` and print one
PASS or FAIL block. They run on a scripted build (`frank-cli` with the `scripted` feature), so no model
or login is needed. `up --scripted` and `verdicts NAME` make that pair themselves when it is missing, so no manual prebuild is needed: the sha is the one `$VERIFY_KIT_BIN/frank --version` prints; when it equals the installed build the pair is copied from the installed binaries in `update.binDir`, and any other sha is built in a clean worktree of that sha through `tools/build-slot.sh`, cached at `$LAND_STATE/scripted/<sha8>` (first 8 characters of the full commit) with a `full-sha` file holding the full 40-character commit, which the kit requires to match. One store, `${PAIR_STORE_DIR:-/tmp/frank-land}/scripted` (the default cache), is shared by every lane: a pair the cache lacks is cloned from it before anything is built, and each new pair is cloned into it. A mkdir lock at `<store>/.lock-<sha>` stops two callers building the same pair at once, whatever their `LAND_STATE`. A lane that cannot write the store (read-only, sandboxed or full) locks at `<cache>/.lock-<sha>` instead, still reuses a stored pair and shares nothing into the store; `prebuild` fails with a message only when the cache itself cannot take the lock. Every reuse of a cached or stored pair prints `verify-kit: cache hit: the pair for <sha> is in <dir>, no build (0 build seconds)`. A new build prunes the cache and the store: a pair of an unlanded head or with a probe PASS is a soft keep, and soft-kept pairs are removed oldest first only while the directory holds more than `PAIR_KEEP_MAX` complete pairs (default 24, about 250 MB each) or its volume has less than `PAIR_DISK_FLOOR_GB` free (else `gate.diskFloorGb`; neither: no floor); the pair just built, the newest pair, `origin/main`'s, a pair in use (a live hold or an open file), the live daemon's, the installed build's, one a kit names and one built under `PAIR_KEEP_SECS` ago (default 7200, 2 hours; no cap or disk floor overrides it) are never removed. Soft keeps also yield to the land state size cap `lanes.landStateMaxGb` (default 6 GiB, env `LAND_STATE_MAX_GB`, `0` = no cap). The prune also sweeps stale `<cache>/.pair-wt-<sha8>` prebuild worktrees under the writer's `.lock-<sha>`, and the `tmp-reclaim` job runs the same prune (land state pass).

When a lane runs `up`, the kit dir gets an `owner` file: line 1 is the lane id (`FRANK_LANE_OWNER`, else `FRANK_LANE_ID`); line 2 is the owning daemon's `FRANK_LANE_SCOPE`, which may be empty; and line 3 is the kit dir as `up` spelled it, from which the reclaim pass takes the root and kit name it gives `down`. The reclaim pass `tools/tmp-reclaim.py`, run by the `scratch-reclaim` and `tmp-reclaim` rows of `tools/schedules.toml`, runs `tools/verify-kit.sh down` on a kit whose recorded scope is the agent dir the lane states were read from, once the lane states report its owner lane settled, with no grace period: the kit goes at the first pass after the lane settles, also when the settled lane is still revivable; a revived lane's kit is kept. A kit made outside a lane has no `owner` file and this rule never touches it, and a kit whose recorded scope is another daemon's is kept too. `--keep <kit dir>` keeps a kit; a `--keep` of a folder above it, as the schedules pass for `verify-kit` and `frank-scratch`, does not.

A verifier lane checks a unit with the `verify-cli` skill at `assets/profiles/base/skills/verify-cli/`. Its `check.sh`
drives the installed binary and a private scratch daemon: version, doctor rows, daemon start, one scripted prompt turn,
`frank status`, `frank config show` and a `frank sessions query` row. The scratch daemon lives under `$TMPDIR` with its
own `HOME` and `FRANK_CODING_AGENT_DIR`, so the check never reads the live daemon. The skill's `covers:` line names
`crates/frank-cli/`, `crates/frank-daemon/` and `crates/frank-chat/`; the verifier's playbook (`playbooks/verify.md`,
step 3) picks a `verify-*` skill whose `covers:` names a path the unit's commit touched. Rust code reads `covers:` only
for installed skills of `kind: visual` or `kind: animation`, to decide whether a verifier PASS counts (see the review
hold below). Run it with `bash assets/profiles/base/skills/verify-cli/check.sh`; it exits non-zero, naming the first failure.

The pot launches the `verifier` seat with the brief line `surface: visual` for visual and animation units: a head that changes chat or panel rendering, or any head a `verify-visual` or `verify-animation` skill's `covers:` path matches. On that line the verifier takes the image-capable model from its seat chain, so it can read images, and captures the surface before and after the change (a web surface with `browser_session`, a window with `computer_screenshot`, a terminal with `tools/visual-capture.sh`). Its report ends with a `VERDICT` line.

## A wanted number of running lanes

`lanes.runningTarget` is the number of running lanes you want, for example `frank config set lanes.runningTarget=100`. It is only a displayed goal: it launches nothing, refuses nothing and does not touch the refill pool. With it above 0, the facts line of `frank status` reads `lanes 12 running, 60 of 100 on this machine, 40 short, …`, with refill on or off; at or over the goal the `short` part is gone. Both counts cover every project's running lanes, so the shortfall is the same from any folder. It includes the lanes this machine placed on another machine and their children, and not the lanes another machine started itself. With `--all` the first number is not one project's and `here` is left out. The default 0 means no target.

## A lane row's tier

A daemon lane row records a `tier`, taken from the seat when the lane is admitted: `lead` is a seat whose delegation is orchestrate. A `unit` is any other lane with no parent or with a lead parent; every other lane is a `worker`.  `frank status` counts running lanes by tier and `frank lane list` shows it; a row from an older daemon reads `worker`.

## What a lane row's playbook records

`lane_runs.playbook` is the playbook file the lane's brief named, recorded as its stem with the `.md` removed (`bug-fix`, not `bug-fix.md`), which is the spelling the daemon's lane row uses for a name (`playbook_name`, `crates/frank-daemon/src/lanes/runtime.rs#playbook_name`); the daemon's row keeps the token `none` where this column records NULL. The archive reads the name from the first user message of the lane's transcript, so a brief that names no playbook records NULL, and so does one that says `playbook: none`; most NULL rows are briefs that never named a playbook at all. A row stored before this change keeps what the old writer put there — the literal `none`, a `.md` suffix or a bare stem — and a plain rerun of `frank sessions archive` over unchanged transcripts writes none of them again, while a transcript that changed, or a row the archive's repair pass rebuilds, takes the new spelling. A grouping over stored rows therefore strips a `.md` suffix and counts `none` with NULL, while `tools/lane-success.py --by playbook` (`SELECT seat, playbook` at `tools/lane-success.py:1482`), `frank usage --group-by playbook` and `tools/harness-usage.py:547` read the raw column and split those rows until they are rewritten.

| column | meaning |
| --- | --- |
| `seat` | the seat the lane ran as |
| `landed` | landed lanes with a measurable landing time (`started_ms <= landed_at_ms`); smaller than the count of `landed = 1` rows |
| `median_landing_min` | median of `landed_at_ms - started_ms` over those lanes, in minutes; `-` when a seat has none |
| `queue_waits` | lanes queued before they started, only when the store has a `queued_at_ms` column |
| `median_queue_min` | median of `started_ms - queued_at_ms` over those lanes, in minutes; `-` when none. The interval runs from the spawner's decision to the moment the lane's session file is created, so it includes placement and workspace setup, not only time spent pending. |

Once the store has a `queued_at_ms` column, a lane that was never queued would record `queued_at_ms = started_ms`, so its wait would be 0; it is not counted. The archive sweep writes `queued_at_ms` from the lane's transcript header (`queuedAtMs`), the same place it reads the start instant from. The spawner stamps it when it decides the lane should run: the daemon's pool refill launch and the `task` tool's child launch. A unit held by the refill holds before `launch`; it is stamped only when it starts, so that held time is not in the number. A lane spawned with no queue (a revive, or any spawn carrying no queue instant) records `queued_at_ms = started_ms`, so its wait is 0 and `--waits` does not count it. While the store has no `queued_at_ms` column, the tool prints `queue wait: not recorded (no queued_at_ms column)` in place of the last two columns.

A close that the settle could not write (another process held the store lock past three tries, 250 ms apart) is made by the next pass that reads the store, before that pass releases or launches anything, with `lanes.refill` on or off, and by the daemon's start. A `running` unit whose last lane has settled is closed from that lane's row: `Completed` closes `done`; `Failed`, `Cancelled` and `Budget` close `failed`, with the same attempt counting as at the settle, whether or not the row is revivable. A `landed` or refused close keeps its landing only while the daemon that missed it runs; after a restart the unit closes by the row's state. The unit is left to the release rules below while a lane for it runs or is parked, when a daemon restart ended its lane, when a lane that did not complete never built a chat (its launch failed), and when the unit entered `running` after its lane settled (someone claimed it again). A retry lane `<unit>-b` or `-c` is matched against the running units only, and not at all when a unit that is not `running` carries the lane's whole label. A lane revived under its own id closes like any other once its last end is not a restart. The pass decides the closes from the units it already read and writes them off the main loop; it starts another pass at once only when a close wrote.

On a refill tick a running unit that none of that closes, whose roster row has settled and is not revivable, is released back to `pending`, with no attempt counted when that row is `Completed`; a live lane, a `Running` or `Unknown` roster row, and a revivable roster row still hold the unit. An in-flight unit keeps the old veto: any roster row carrying its label holds it, so it closes as `failed` only when no roster row names it. A running unit with no live lane is settled by the error of the last roster row carrying its label. A lane that ended in a capacity outage (the provider at capacity, overloaded, or HTTP 429), a rate limit or an exhausted quota named only in the provider's words (`rate limit`, `too many requests`, `insufficient_quota`, `quota exceeded`, `billing` and the rest of the provider-error wording in `frank-types`, since an error inside a stream or a 403 quota body carries no 429 or 402), a credit outage (HTTP 402, `credit balance`, `out of credit`), a provider that stayed unreachable past `retry.outageWaitSecs`, or a machine that stopped answering (`unreachable: <machine> did not answer for <n>s`) closes `failed` without counting toward `lanes.refillRetryCap`; it is not offered again by itself. A unit stranded by a daemon restart goes back to `pending` with no attempt counted. Every other failure still counts, including a worker process that exited and a lane task dropped before it settled.

A refill unit's lane that runs on a peer closes its unit at its settle here, through the same step as a local lane: a completed lane closes `done`, a failed or cancelled one closes `failed` with the counting above, and a `BLOCKED` report posts its inbox item on this daemon. The unit is closed before the lane's row settles, so a daemon restart between the two settles the lane again and a unit already closed is left alone. A settle's store work runs off the daemon's main loop. The store lock refuses at once, even when its holder is the same daemon, so the daemon takes one turn at a time for its refill writes: closes and holds, a top-up pass, a launch's owner row or put-back, and the idle check's read. The start reconcile takes a turn too: it reads and writes the store off the event loop, and it runs before the start top-up. It looks at the lanes after its reads, and a unit whose label a `Running` roster row carries, such as a lane still being admitted, is not released. A close that waits for its turn blocks nothing else, and lanes that end together close one after another. A lock another process holds is retried outside the turn, so it delays only that settle. A close still waiting when the daemon stops leaves its lane row `running`, so the stop lists the lane for the next start, which resumes it and its settle closes the unit. A cancel that lands after the peer's result arrived does not drop that report: it still goes to the parent's mail, to `--report-to` and to the saved report.

With `lanes.refill` on, the idle exit waits while the pool holds a ready unit. The check reads nothing on the daemon's main loop: it answers from its last read of the store and starts the next one on a blocking thread, so a unit added within one `daemon.heartbeatSecs` of the exit can be missed until the next start.

A landed row whose `landed_at_ms` is before its `started_ms` has no measurable landing time, because `started_ms` was set after the lane landed. A landed row with no `started_ms` or no `landed_at_ms` has no duration either. Both kinds are left out of `landed` and the median. Each kind has its own line below the table: `landing: N landed row(s) have landed_at_ms before started_ms ...` for the first and `landing: N landed row(s) have no started_ms or landed_at_ms ...` for the second. A line prints only when its count is non-zero.

## Where the refill takes its work

`lanes.refillSource` names the sources the refill feed reads, in order: `github`, `vault-queue`, `checklist`. The [settings table](settings.md) says what each one reads. In the global `settings.toml`:

```toml
[lanes]
refillSource = ["github", "checklist"]
refillFeedCommand = "python3 tools/queue-feeder.py"
```

The daemon hands the list to the feed command as `FRANK_REFILL_SOURCE=github,checklist`. It reads both keys at start, so a change needs a daemon restart. An empty list leaves the choice to the feed command. The feed still runs only when `lanes.refillFeedSecs` is above 0, and the pool launches units only when `lanes.refill` is on. Every `queue-feeder.py` run (daemon, hand or scheduled, `--source merge` included) keeps pending units within `lanes.refillTarget` when that is above 0, and `queue-feeder.py --check` uses that number as its floor when it is lower than `feederCheckFloor`.

To see what a source would give without writing anything, run `python3 tools/queue-feeder.py --source github --dry-run`.

## The brief's ask line (`lane_runs.ask`)

A brief may carry an `ask: <id>` line: the first line of the brief that starts with `ask: `, where `<id>` is the `user_asks` row the lane serves. The archive reads the digits after `ask: ` and writes them to `lane_runs.ask` (`ask_of_brief`, `crates/frank-archive/src/session_archive/brief_lines.rs`). `ask: none` is allowed and names no ask, and a brief without the line names none either. Only an explicit `ask: <id>` line links a lane to an ask. `frank status` uses the column to name the lane that serves an ask, it shows that ask as `LANDED <sha>` once the lane lands, and as `FAILED` or `CANCELLED` with the lane's reason when the last lane to end did so ([sessions.md](sessions.md), "Ask states"), deriving the state on read. The link runs one way: the lane points at the ask, and the ask row is not changed.

## Issue column

`lane_runs.issue` is the issue the lane's first brief says it works on. The archive reads it first from
the brief's `ask:` line: the first `#N` on the first line that starts `ask: ` (`ask: the user, asked 472 times (an earlier issue)`).
With no `#N` there, it reads the goal line (the first `#N` of the first non-empty line after `# Goal`, or of a `goal:` line), else a line that states it: `Issue: #N`, `Issue #N:` (text may follow) or `Issue #N` alone, `Fixes #N`, `Closes #N`,
`Resolves #N` or `Refs #N` at the line start. A number only mentioned elsewhere (context, pasted orders, `>` quotes,
fenced blocks, `(#N)` in prose) records none.

Rows already stored are left as they are. The archive pass rewrites a row's issue only when it re-reads
that lane (its transcript changed, or the row still lacks its start time or ask check, or has a stale playbook label);
there is no one-off re-derive.

## The asks table (`frank status --asks`)

Run `frank status --asks` in the project folder. It prints one row per issue returned by `gh` for the
milestone named by `gate.statusMilestone` in that folder's `.frank/settings.toml`, up to 1,000 open
and closed issues combined, and one row per chat ask the user typed since the start date (the local day
after the earliest issue whose text names `(last <date>)`). A repeated or reworded chat ask is one row, with
its newest words and date. Rows are newest first, and every row is listed, asks with no job on record included. If the milestone is not set, the message names the folder the command ran in. If
the session archive cannot be read, the table still prints with a note.

## Repeat check

A writer `task` launch is refused as a repeat (`repeats lane-N`) only when it would build the same job
as a READY or running lane of the last 14 days in its repository. The check reads each item's seat,
`# Target` paths, goal and `supersedes` line. `frank lane spawn` now applies the same repeat check
daemon-side and refuses with `frank: spawn refused: repeats lane-N: ...` (exit 1), not only the `task`
tool. Five rules, in `crates/frank-tools-lanes/src/tools/task/brief_check_repeat.rs`:

1. A reviewer item (`reviewer`, `reviewer-fast`) is never checked: a review builds nothing.
2. The caller, its children and its ancestors are exempt: a lane of any of them is never a repeat. The caller's own branch is its own lane record, so the id match covers it.
3. A `supersedes lane-N` line, in the goal or the task text, names a lane the check skips. A unit seat (a lane under a seat other than `root`) is refused with the concrete `supersedes lane-N` for the repeated lane, telling it to put `supersedes lane-N` in this item's goal and call `task` again instead of stopping; a root caller's refusal keeps the generic text.
4. Goals that both have a fingerprint and differ are never a repeat on overlap alone, at any target count; bare numbers are kept in the fingerprint, so goals differing only by an issue number differ. A launch whose goal names different issue numbers (`#NNN`) from a prior lane's goal is not a repeat, and a launch that names a goal is not a repeat of a lane whose brief names no `# Goal`. A same-goal launch is still refused.
5. A writer item whose `# Target` names one or two paths repeats an earlier lane only on the same goal; two goal-less briefs do not differ, so they fall to the overlap rule. Three or more paths keep the overlap rule: a goal-less launch is refused when its non-hot `# Target` paths (all but `docs/` paths and the script `gate.cargoRunner` names) overlap by 75 percent.

## A head gets one review from one parent

A reviewer or verifier `task` item is refused before any child starts when the same parent already holds a
verdict on the head the brief names, or any launcher (any parent, or none) already has a reviewer or
verifier still running on that exact head with the same model: that review is already underway or done, so a
second child on that head with that model spends a review twice. The state is the child registry the `task` tool already keeps plus the daemon's lane roster, so the check adds no store and
no setting (`review_head_problems` in `crates/frank-tools-lanes/src/tools/task/brief_check.rs`, called from
`spawn.rs` before any child is allocated). It reads the parent's settled children of that seat for verdicts
(settled rows stay owner-bound: only the caller's own children count) and every still-running reviewer or
verifier of that seat for the head and model recorded at launch — its own registry rows plus the daemon
roster's running lanes carrying a review head, so a reviewer another session launched counts — takes each
settled child's
verdict from its own transcript with the reader the review gate uses (a verifier's `VERDICT PASS` and a
reviewer's `VERDICT: PASS` both count), its head from the head its report names, and compares two heads by the
commit they name, so `the head 14e6845a` and the full sha are one review. PASS, FAIL, FINDINGS and BLOCKED are
verdicts; any other word, or a child whose run did not complete, means it ended without one. An archived
PASS row written under an older ingest revision is blanked and re-ingested a capped batch per backfill pass
(`HEAD_REVISION` in `crates/frank-archive/src/session_archive/review.rs`), so a landing right after the install
can read PASS=0 until the backfill catches up; FAIL/FINDINGS/BLOCKED rows count at any revision. The refusal names
the earlier lane and its verdict.

A reviewer child's task result carries one `VERDICT:` line. A revived reviewer (`write agent://<id>`) writes into
the same transcript. A new review begins only when the parent sends a message to a reviewer that had settled
completed, with its report: that revive writes a `frank:review-round` entry into the transcript (a compressed one is
rehydrated first), and the task result and the review archive read what follows the newest such entry. A verdict
steer, a wake-up, a daemon restart that resumes the lane, or a message to a reviewer that failed writes none, so it
continues the same review, where every earlier FAIL still counts. A verdict is an accepted yield's correctness field,
`VERDICT:` line or P0/P1 finding, or a `VERDICT:` line in the reviewer's reply text. When nothing after the newest
entry holds one, only a FAIL from before it still counts: an earlier PASS does not, so the new review has no verdict,
the child settles failed, its archive row records none and the earlier lane's row keeps its own. A transcript with no
such entry is read whole. A `VERDICT: FAIL` in the reply text of what is
read is FAIL, whatever a yield says; no later answer in the same review turns it into PASS. The reviewer's own last
`VERDICT:` line stays when it says the record's word; when its findings or fields say another (a `PASS` with a P1 finding), the record's line replaces it, and a
report with no such line gets one appended.

The refusal reads like this:

```
task item 1 (reviewer-2): this head already has a verdict from lane-1 (PASS): use it instead of launching a
second reviewer on the same head; a different head is a new review, and a child that ended without a verdict
is not counted
```

A still-running reviewer or verifier on the exact same head with the same model is refused too, naming the
running lane (or the running child's id when it has no lane yet), because its verdict is already in progress:
`this head already has a {seat} still running on {name} ({model}): verdict in progress; do not launch a second
{seat} on the same head with the same model; a different model on this head, or the same model on a different
head, is a new review`. Models match up to a provider prefix, so a stored `meta/muse-ember-1.1` and a launch
naming `vercel/meta/muse-ember-1.1` are one model. A different model on this head launches, as does the same
model on a different head. A settled PASS or FAIL verdict wins over a running refusal, and a running refusal
wins over a BLOCKED verdict; a running child is refused even when the brief names it. The running check
reads one snapshot of the whole child registry at launch, taken before any item of the call is allocated,
plus the daemon roster at that same moment, so a running reviewer from any launcher counts — including one
another session launched, whose lane the local registry never sees (duplicates span many parents, including
root-launched ones with no parent); siblings in one `task` call are not counted against each other, and a
reviewer launched concurrently after the snapshot is not seen by this check. The settled-verdict check stays
bound to the caller's own children. The model compared is the launch's resolved model — the item's own, else the
`Workers:` binding, else the first of the seat's `[modelRoles]` rows that resolves in this catalog, as the
lane's own launch picks it — and the running row records that same model. A spawn with no named model takes
the grant an ancestor set for its seat (`--model-for`) before the role models sent with a placed tree or the
seat's `[modelRoles]` row (the daemon applies this at spawn); the duplicate-review model comparison in the task tool does not yet include ancestor grants, so
two reviewers on one head can both launch when a grant names a different model.

A reviewer or verifier brief that names no head is refused too, because the review gate binds a verdict to the
exact head: the refusal says a `{seat}` brief must name the head it reviews, and tells the caller to write
`the head` followed by the sha. That form takes precedence over an earlier incidental head mention, and when
a brief names two heads, the later named head binds only when a delta cue (`to`, `now on`, `after`, `from`)
directly links the earlier `the head OLD` mention to the later `the head NEW` mention (e.g. `the head OLD to the head
NEW`, with only spacing or punctuation around the cue), so the delta review is not refused as a repeat of the earlier head's verdict; a brief that names the new
head first and only later mentions `the head OLD` (e.g. `Review the head NEW; the earlier review covered the
head OLD`) binds the new head through the leftmost `the head` match. A line-start head declaration (`Gated head <sha>` or `the head <sha>`) still outranks
both, so an incidental `the head` mention later in the brief cannot rebind the review to a different head.

Four cases are not refused. A different head is a new review. A child that ended with no verdict (budget cap,
cancel, failure) proves nothing about the head. A BLOCKED verdict does not refuse a new brief that names that
earlier lane, because the caller is saying what changed; a PASS or FAIL always refuses, and when several
children hold BLOCKED on the head every one of them must be named. The reviewers one `task` call fans out to
for the configured `task.panels.reviewer` panel are not refused by each other: the check reads one snapshot of the
parent's children, taken before any item of the call is allocated, so a second call on that head, after one of
those children has settled, is refused. The registry lives in the daemon's memory, so a child that settled
before a daemon restart is not seen; the ledger and the review
hold are unchanged.

The daemon adds a second, admission-time reservation on top of that launch check: in `reserve_admission` (`crates/frank-daemon/src/lanes/runtime/spawn.rs`), after the seat and working directory are final and before the lane is reserved, a reviewer or verifier spawn pinned to a full 40- or 64-hex committed head — `pin.is_some()` and `review_head` equal to `pin.base` — is refused `Busy` when another lane is already `Running` on the same canonical repository (`project_root` of its cwd, or the row's persisted `project`) at the same full head, claimed for a DIFFERENT requester, the refusal naming the claiming lane; the `review_requester` helper maps a spawn (or persisted row) to its requester — its parent lane, else the scheduler (any key), else ad-hoc/chat — so one requester's own panel (including a multi-model fan-out) is always admitted while a second requester's spawn on that repository and head is refused whatever model it names. The check and the reservation run in one synchronous span on the daemon's single event-loop thread, with no new lock or store, so two simultaneous spawns on one head cannot both be admitted. Because it reads the persisted roster, a claim made before a daemon restart still refuses a duplicate after it. A roster row with neither a project nor a cwd names no repository and is skipped — it is not reserved against and its repository is never guessed — so a review running under such a NULL-checkout row can still be duplicated; deepening that case is left to later work. A head that is not a full 40- or 64-hex sha reserves nothing and is admitted as before. The reservation applies only to pinned committed-head spawns — `pin.is_some()` and `review_head` equals `pin.base` — while working-tree `/review` spawns, which carry only `review_head` and no pin, are not reserved.

A writer brief whose `# Target` names a path an installed skill's screen check covers is refused under `task.briefCheck` unless an `# Acceptance` line runs that check's command. `--bin PATH` or `--bin=PATH` may stand anywhere and name the writer's own build; where `check_command:` has one, the line needs exactly one, with a `/` in PATH. Further flags are allowed, except `--help`, `-h`, `--changed-since` and `--frame`, with which the line compares nothing and does not count. A line that checks some tabs with `--tab` is accepted in a brief, while the landing rule below asks for the whole check. A relative Target is read with its `.` and `..` taken out. A Target is judged by its own path and by the tracked files it names as a folder or a glob, and an absolute or `file://` Target inside the checkout is read relative to its root. A bare word without backticks is read as a path only when it has a `/` and holds a `*` or a `.`, or ends in `/`. A skill sets the check in its front matter: `check_covers:` lists the paths (a comma list or a YAML list, as `covers:`), and `check_command:` gives the command. The rule applies only when the command's script, the word of it with a `/`, is in the lane base, so a project or base without the script is not held to it; a read-only brief is not. For the shipped `verify-visual` skill the paths are those in its `check_covers:` and the command is `python3 tools/screen-gate.py check --bin target/debug/frank`. The refusal reads: ``brief: `# Target` names `crates/frank-panel/src/lib.rs`, which reaches a path the `verify-visual` skill's `check_covers:` lists; add an `# Acceptance` line that runs the check: `- `python3 tools/screen-gate.py check --bin target/debug/frank` exits 0` `` The rule runs in `check_brief` (`frank lane spawn`) and in the task tool's own check (`spawn.rs`). `frank lane spawn --repo` or `--machine` is not checked: it has no local checkout to list tracked files from. The check it is in `crates/frank-tools-lanes/src/tools/task/brief_check_panel.rs`.

An `implementer` item whose `# Target` it could not write is refused at launch, whatever `task.briefCheck` says. An `implementer` seat with no `write(glob)` scope writes only inside its run directory, so such a lane would end BLOCKED. The `# Target` of the `task` text and the `target` field are both read, `(new)` paths included. Only absolute and `~` paths whose first component exists are judged, bare ones such as `/private/tmp/ci-wt/22933` included. A `shared` item may write anywhere under its run directory. Any item may also name a path git does not ignore in the run directory's checkout, in the named `repo`'s checkout when that is the same repository, or in the repository's main checkout: the lane maps it into its own folder. Anything else is refused: another repository, another linked worktree, `/tmp` scratch files and ignored paths such as the root's `notes/`. Read-only seats, relative paths and `machine` items still launch. To fix it, set `cwd` to the checkout that holds the path (or use `shared` or `repo` so the lane runs there), or keep scratch files inside the run directory.

`frank lane spawn --write` picks the brief check by the rule a `task` item meets, from the tools of the `--role` seat (`task` when absent) as this CLI loads it: a seat with `edit`, or a `write` not confined to `research` or `scratch`, is held to the writer checks, and any other seat, a `tools.readerRoles` seat or `reviewer-fast` to the read-only check. `lanes.readOnlySeats` does not choose the check, so a seat listed there that has `edit` keeps the writer checks.

Before it asks the daemon, `frank lane spawn --write` fetches the default branch, and a git command there that prints nothing for `task.claimPushTimeoutSecs` seconds is killed. git stays in the terminal's process group, so a passphrase prompt can be answered and Ctrl-C reaches it; the cut therefore kills git and its descendants (ssh, a remote helper) each by pid, never the group. When stdin is a terminal and `frank` is in its foreground, the terminal's modes are then put back as they were before git started, so a cut passphrase prompt does not leave echo off, and input not yet read is dropped if the modes had changed.

An item with no `machine` whose `repo` is an absolute path that is not a directory is refused at launch with `repo <path> does not exist on this machine`, `shared` and `cwd` items included. The brief's `repo:` line, for the child and for a verifier brief, names the run directory when the item's `repo` is a checkout of the same git repository (a shared or linked-worktree child runs there, so the line never names the main checkout while the child runs in a worktree); otherwise it names the item's `repo` as written. A `machine` item always keeps its raw `repo`.

A `task` item whose brief names a playbook that no playbook directory holds is refused at launch, the refusal naming it and the playbooks there are. The name is taken with or without `.md`, as a path or a skill address; `none` and `n/a` name no playbook, a run that lists no playbooks accepts any name, and the batch's other items still start.

A settled reviewer row with no VERDICT line counts as no review, even when its run completed. `tools/review-gate.sh` with no PASS on the head then prints a `review-gate:` line naming the count and asking for one reviewer on that head again, and exits 2. The bound is two such rows per head (`REVIEW_NOVERDICT_BOUND`, default 2): from the second, the gate prints that the head is hopeless and does not re-dispatch. The gate never spawns the reviewer itself; the owning pot does.

## A reviewer refused while its provider is down parks, not fails

A reviewer child (`crates/frank-daemon/src/lanes/runtime/spawn.rs`) is refused at admission while its provider is down, like every other spawn: `local_refusal` answers that no lane is admitted on a down provider until a probe answers, and for a spawn that stays on this machine that check ran before the lane was reserved, so the refusal left no lane row at all. A reviewer is the one exception: it reserves first, and when the refusal is the down-provider one its reserved row settles `Failed` under the pause text `provider <p> is down: lane paused until it answers` (`revive::LANE_PAUSED` in `crates/frank-daemon/src/lanes/revive.rs`) with its lane in the outage's paused set (`crates/frank-daemon/src/lanes/outage.rs`, `Outages::pause`), so the answering probe revives it through `revive_paused` (`crates/frank-daemon/src/lanes/runtime/revival.rs`) on the model its row reserved, running the task text the spawn carried. The refusal happens before the spawn's brief is rendered, so the parked pause preserves the admission intent the spawn carried: its requested `thinking` level and, for a manual resume whose provider was down, the captured `resume` transcript, stored on the pause with `verbatim: false`. The revive therefore renders the brief through `render_brief` exactly once (in `place_and_start`) and resumes the captured transcript when one was carried, even when the task text is empty. Pauses of lanes that already ran are unchanged: their brief was rendered at admission, so they store `verbatim: true` with no captured level or transcript, and the row carries both. It is not dropped as a refused spawn with no lane. A reviewer refused for any other reason (disk floor, pause, caps) settles `Failed` as before, and every non-review seat keeps the pre-reserve refusal exactly: provider up, the reviewer is admitted unchanged.

## What ends a provider outage

A provider that runs out of credit pauses its lanes. The daemon probes it every `accounts.transientCooldownMs` with one short request, sent at the settings' `defaultThinkingLevel` clamped to the probed model's levels, so a model that requires reasoning accepts it. A reply to the probe ends the outage. An error does too when the provider answered with an HTTP 4xx other than 401, 403, 408, 424, 425 or 429, and the error is not a credit or quota answer; a 400 about the request's own shape therefore ends it. A 5xx, a refused login, a timeout, a busy provider or a transport error keeps it. Each scheduled probe makes one request, on the next account of the probed row in turn: its stored logins, then its keychain login, then its saved keys, so the outage ends on whichever answers; a probe does not try a second account in the same tick. The log line `is answering again on <model> with <status>` names what ended it, and the paused lanes revive once.

## reload-keeps-jobs

`bash tests/lanes/reload-keeps-jobs.sh [--repeat N]` checks that a daemon reload keeps the work it is
running. It starts a scratch daemon with `tools/verify-kit.sh up` (which makes the scripted pair when missing), runs three kinds of work on the scripted
provider (a foreground bash call, an async bash call and a child lane's bash call), reloads the daemon the
way an install does (a new `frank-daemon` file at its own path), and keeps a case only when the shell that
ran it wrote its own marker after the reloads. `--repeat N` reloads N times. `RKJ_SLEEP_SECS` (default 55)
sets how long each case sleeps. A cut case exits non-zero.

The daemon binaries come from `VERIFY_KIT_BIN`, else the `update.binDir` of the agent dir's `settings.toml`, else the directory of the `frank` on PATH. The agent dir is `VERIFY_KIT_V3_AGENT_DIR`, else `frank_agent_dir` of `tools/agent-dir.sh` (`FRANK_CODING_AGENT_DIR`, then the running daemon's socket, then `$HOME/.frank/agent`). When `VERIFY_KIT_BIN` is unset, `claim` and `up` do not stop on a failed daemon status probe; `up` runs the installed build and prints the probe's failure on one stderr line, and it exits 2 only when the installed build's sha cannot be read; every other verb still exits 2. `claim` needs no reachable daemon: when `frank` is not on PATH or `frank daemon status --json` fails it skips the daemon-build comparison, while a daemon that answers must still report the installed build's own build, else it exits 2. Every verb that needs a binary, claim included, reads the installed build from the bin dir (`VERIFY_KIT_BIN`, else `update.binDir`) by running `frank --version` there, never from the PATH `frank` (which is only the presence check). `up` reads the scripted pair
from `$LAND_STATE/scripted/<sha8>` for the sha that `frank --version` prints there, cloning it there from the shared store (`PAIR_STORE_DIR`, above) when the store has it. See `docs/daemon.md`
(Scripted build) for why the scripted feature and `FRANK_SCRIPTED_REPLIES_FILE` are needed.

With `factory.enabled` on, a verifier brief must carry a build of that head: the absolute path of an existing executable built from that head, with the head sha beside it. Or it carries the exact words `the diff ships nothing the binary builds` with a checkout path at the head. The task tool refuses a verifier brief that names neither, at launch. With `factory.enabled` off, the build line is not required.

A verifier can start in a checkout of the commit its brief names. This applies when a `verifier` task item has no `cwd`, is not `shared` and names no `machine`. Every 7 to 40 character hex token in the brief (excluding the appended `repo:` line) that resolves to a commit in the directory's clone is collected, and the short and full forms of one commit count once. One `git merge-base --independent` call then drops any commit that is an ancestor of another named one, or is already on origin's default branch (`origin/HEAD`). What is left decides where the lane runs:

- Exactly one commit is left: it is the unit's head. When it is the directory's `HEAD`, the lane runs in the directory. Otherwise it runs in its own detached worktree at that commit, retired when it settles.
- Several commits are left, or none (all are already on origin's default branch): nothing is moved, even when `HEAD` is among them. The lane runs in the directory, and the parent and the child get a note that names the commits. A verifier that asks for `isolated` (with no `cwd`, not `shared`, no `machine`) always has its own worktree: when the brief names exactly one commit and origin's default branch already holds it, the worktree is at that commit; otherwise it is at the directory's `HEAD`, and the same note names that commit.
- The brief names no sha that resolves: the head it names is fetched from `origin` for a worktree at it, or the spawn is refused and names it (`base commit <sha> is unavailable`). A short sha that the clone cannot resolve is refused.

The lane row's `review_head` holds the picked commit, else the head the brief names, so the duplicate-review check above still works. When nothing is picked, it is empty for a brief that names no head in a form such as `the head <sha>` or `commit <sha>`. An `isolated` verifier placed at the directory's `HEAD` records `<HEAD sha>^0` instead: git reads it as that commit, so a revive cuts the worktree there again, and the duplicate-review check skips it, because that commit is not a head under review. An `isolated` verifier with a `cwd` and nothing picked records nothing.

A verifier in its own worktree leaves the parent's checkout where it was. The parent's gitignored files and builds are not in the worktree, though a path written in the brief stays readable. The child's task text gets a `Checkout note:` line, and the spawn result's `Notes:` list gets a matching line, naming the commit the parent's checkout is at.

Revival keeps the same place. A verifier gets a worktree again, at the same commit, only when its row records that it had one (a recorded start head). Any other verifier comes back in the directory it ran in, including one whose row was written before this rule.

A brief with no sha changes nothing, and an item with an explicit `cwd` runs in that directory. A `verifier` item that asks for `isolated` (not `shared`, no `machine`) also gets its worktree at the picked commit, with or without a `cwd`, and is refused the same way when that commit is unavailable. When the one commit left is not `HEAD`, a `shared` or `machine` item only gets the two notes, saying the directory is not at the named head: the child tests it through the build the brief names or its own checkout, and says which.

## A refused head comes back once

The review hold refuses a head whose reviewer child answered anything but a PASS verdict. That refusal line now carries the reviewer's findings, bounded at 2048 bytes. The implementer's own saved session is revived once with those findings, so it repairs the work instead of the unit being dropped as refused.

A `READY <sha>` yield from a writing unit (a depth-1 lane that may commit and has the `task` tool) runs no review hold: the hold runs at the landing, not at the yield, and passes the head when a reviewer on the final head returned `VERDICT: PASS`, or the head's change needs none. A reviewer or verifier child that ended without a verdict (failed, cancelled, or budget) is not counted and does not veto; a completed FAIL still refuses, and at least one PASS from a counted child is still required. The verifier is the seat `lanes.verifierSeat` names, and that seat alone is counted: with `lanes.verifierSeat = "verifier"`, only a `verifier` child's verdict counts, so a `verifier` child with a FAIL refuses the head and one with a PASS passes it. For verifiers only the newest child on the head gates: a still-running verifier refuses, otherwise a later PASS supersedes an earlier FAIL on the same head. A commit whose whole diff is under `docs/` keeps an earlier PASS; any commit touching a file outside `docs/` needs a fresh PASS. A reviewer counts for a head only when the head its review records is that head: the full sha its report's `Reviewed` line (or a verifier's `claim <sha> in build <sha>` line) names, else the full sha its brief names. An abbreviation records no head. That is the value `review_runs.head_sha` takes. A reviewer counts when its head is the head being landed or the earlier commit a mechanical commit carries; a reviewer that records no head, or another one, counts for nothing, whatever time it started. A `BLOCKED` yield on a head already in trunk is accepted, because such a head owes no review or gate. The landing still applies the playbook's required seat gates.

A rendering head needs a verifier that looked at it. The head's changed files are those from its merge-base with trunk to the head. A required verifier PASS is refused while an installed skill file, the skill settings or the app config cannot be loaded, whatever the head changes, since the unread skill may cover one of its paths; repair what the refusal names. When one matches a `covers:` path of an installed skill of `kind: visual` or `kind: animation`, a verifier PASS counts only when that verifier's brief had the line `surface: visual` and its report names at least one image file that exists. The picture counts when it exists on disk where the hold runs, or when the verifier's yield recorded it: the yield tool writes into its tool result details, which the lane transcript keeps, each image file the report names that exists at yield time. So a capture under the verifier's `TMPDIR` still counts after the lane settles, or when the verifier ran on another machine. A report that names no image, or a file that never existed, is still refused. Otherwise the PASS does not count, and the refusal says what the parent must do. It is part of the review hold the daemon runs when it lands a `READY` head; `tools/review-gate.sh`, the hand landers' gate, does not apply it. With no such skill installed, or on a head that touches none of the covered paths (for example docs, tools or daemon only), nothing changes.

The bound is one round per lane. It is recorded by a marker file named `review-rework`, written beside the child ledger the session owns before the rework lane starts. The marker also records whether the round has started. A reload, stop or kill of the daemon during the wait leaves a round that was taken and not started. The next daemon start continues it. A marker written by an older build counts as started. A cancel of the refused lane marks the round started, so no rework starts, also after a reload. At continuation, a refused head that is already in `lanes.reviewBase` is not reworked, and a refused lane that was already revived is not reworked again. A paused or safe daemon, or a disk under its floor, leaves the round pending. The rework lane starts once the refused lane has finished settling and released its session. A continued rework also waits while a child of the refused lane is still running. Cancelling the refused lane while the rework waits stops it. A cancel while the rework is being admitted also cancels the rework lane, before it sends a model request. A second FAIL, or a rework that is itself refused, finds the marker and starts no second round. The daemon's own rework whose session file is held by the daemon's idle chat (a client has it open, its turn runs, or it waits for a background job or child) is skipped before the marker is written, with the log line `frank-daemon: lane <lane> not reworked: <reason>`, so it spends no round. If a client opens the session after the refused lane settled but before the rework starts, the rework waits until the client lets go, logging `frank-daemon: lane <lane> rework waits: <reason>` once; the round is used by the rework that then runs. The `task` tool writes the marker first. A refused start, such as a rework refused because a client has the session open, gives the round back. A lost reply, a timeout or a transport error keeps it spent, since the lane may be running. A rework that did start counts even if it later fails.

A side-panel head also needs the screen check to have run green. It applies where the picture rule does, a required verifier PASS, when the head changes a path in an installed skill's `check_covers:` and the script of its `check_command:` (the word with a `/`, outside `--bin`) exists in the head; other projects and older heads are not affected. The PASS counts only when the last finished run of the check that the verifier's transcript records, since the verifier was last given its work, is a `bash` call whose result has `exitCode` 0, directly or through the background job it moved to. An earlier green run does not outweigh a later red, partial or piped one; a run that only asks for help is not a run. "Last given its work" is the child ledger's newest start for the verifier, written at its first brief and at each revive. The report's own words are not read. The command must be the `check_command:` with its `--bin` value replaced by the verifier's own binary, as `--bin PATH` or `--bin=PATH` (a `check_command:` with no `--bin` takes one the same way), `PATH` holding a `/`, so the shipped command counts as it is; the script may be named by an absolute path that ends in it; any other flag, such as `--help`, `--frame`, `--changed-since`, `--tab` or `--refs`, does not count. Before it only `cd DIR &&` steps and `NAME=value` assignments may stand; redirections and later `&&` steps are allowed; a pipe, `;`, `||`, `&`, a second line or a subshell is refused, because the exit status 0 would no longer be the check's. What this does not prove: that the directory it ran in was checked out at the head, that the binary at `PATH` was built from it, or that a message steered into a lane the daemon still held (it writes no new start) did not move the verifier to another head. A revive the daemon made itself gets its ledger start when the parent first follows it, so a run finished before that does not count.

Both rules run in the review hold, which only the daemon's own landing of a settled top-level lane under `task.autoLand` calls (`crates/frank-daemon/src/lanes/runtime/turn.rs`, `land_deferred`). `frank land` and `frank-factory land` (`crates/frank-build/src/land.rs`, `review_enforced`) and the shell landers run `tools/review-gate.sh` instead, so neither rule holds a head landed by those routes.

## What a revive replays

A revive sends the session's messages again through `transform_messages` (`crates/frank-ai/src/transform.rs`). Thinking blocks are replayed only for the same model, provider and API, and, for a finished turn, only while what it was bound to is unchanged. Thinking of the current tool-use turn (the messages after the last assistant reply that calls no tool) is kept, including across the user reminders and steers the loop injects. Thinking of a finished turn, signed, redacted or unsigned, is kept when the reply's `replayKey` still matches. The agent loop stamps it from the request as sent, as `{env}:{hash}`: `env` is a fingerprint of the system prompt and tool definitions, and `hash` covers, in message order, the id and text of every earlier tool result and the signature (or text, if unsigned) of every earlier thinking block that request sent. `env` is compared with that of the current turn's first stamped reply, or of the current request when the turn has none yet, so tools added mid-turn do not change which finished turns are replayed. A kept finished turn leaves the request prefix as it was, so it stays in the prompt cache. A changed tool list or system prompt at a new turn, a pruned earlier tool result (pruning changes only the live transcript, so a resumed session has the full text again) or dropped earlier thinking no longer matches, and that thinking is dropped, because the provider refuses it with HTTP 400. A reply saved without a `replayKey` is dropped the same way once its turn finishes. Thinking from another model is dropped, not sent as text; the reply's text and tool calls are kept.

A signed thinking block is replayed only while the prefix it was created under is unchanged. Anthropic binds a signature to the whole request prefix, the system prompt and every message before the block, and refuses a block minted under a different one with HTTP 400. The session store computes that floor (`SessionManager::thinking_floor`, `crates/frank-session/src/session/store.rs`) and the request carries it in `Context::thinking_floor`: the oldest messages a rewrite left behind. A compaction rewrites the prefix for the messages it kept, and a changed system prompt rewrites it for every message before the prompt entry, so a signed or redacted block below that floor is dropped after either one.

## Wait reporting (tools/lane-success.py --waits)

`tools/lane-success.py --waits` reads the live store through `frank sessions query --readonly --json`, so it needs `frank` on PATH. When `frank` is not on PATH the report exits 2. The window is the last `--days` days, counted from each lane's start time, else its updated time.

The report prints three figures:

- Queue wait: `slot_wait_s` plus `load_wait_s`, counted only on rows where both are recorded.
- Per-seat waits: `child_wait_s`, `job_wait_s` and `idle_s`, each averaged on its own.
- Landing duration: BLOCKED. No ready event is recorded in `lane_runs` or `gate-steps`, so the time from ready to landed cannot be computed yet.

A NULL value is skipped. Each average prints beside its `n` and `null` counts, so an average built from few rows is visible as such.

The archive fills `slot_wait_s` and `load_wait_s` from `wait.log` in `BUILD_SLOT_DIR`, else in `gate.slotDir`. Each second of a lane counts once and a child or job wait comes first, so a build wait inside one of those is counted there. A row stored before this keeps its old value until the lane's transcript file is read again.


## Which seat a lane runs as

A lane runs as a seat, and the two unit seats split by what they own. A `frank` is a unit agent: it owns one brief and takes it to a gated branch, handing reading to `explorer` children and edits to `implementer` children. For a child whose parent is a lead (`orchestrate`) the `READY <sha>` yield is a `Handoff`: the child commits on its branch, runs the checks that need no compiler, then yields `READY <sha>` with the commands its lead must run on the build, and starts no cargo, gate, reviewer or verifier; a unit launched by root yields `READY <sha>` on its exact head with no gate when `task.carGated` is on: the daemon pushes the branch and the land car gates it. With `task.carGated` off, it gates itself with `tools/build-slot.sh <lane> frank-factory gate` and yields READY on the printed sha. A `lead` is an orchestrator of units: it runs a wave of units as `frank` pots, drains them, and never writes product code. It cuts a landing candidate when 5 READY units wait or one has waited 30 minutes, and keeps launching meanwhile: each candidate starts from current origin/main in its own integration worktree, units that share a file go in the same one, and none is stacked on an unlanded candidate unless its code needs it. It builds and gates each once through the build slot, starts its reviewer and verifier together, and queues it with `python3 tools/land-queue.py add`. When main conflicts with a candidate, it re-cuts only that one.

The six lead-shaped playbooks (`orchestrate`, `autonomous-run`, `drain-mode`, `hillclimb`, `multi-phase-plan`, `overnight`) route to `lead` in `tools/playbook-roles.toml`; every other playbook routes to the unit seat its job belongs to. The split is a rename of the deep seat with no workflow change: the same playbooks, the same drain and the same landing.

A lane of a read-only seat (`lanes.readOnlySeats`) cannot build: its shell runs a `cargo` command only in the plain read-only forms, `cargo --version`, `cargo -V`, `cargo --help`, `cargo -h`, `cargo help ...`, `cargo metadata ...`, `cargo tree ...`, `cargo <subcommand> --help`, `cargo <subcommand> -h` and `cargo install --list`, past an optional `+toolchain` word, and only with no quotes, backslashes, substitutions, redirects, comments or wrappers. A command that only searches or prints (`git grep`, `git log`, `git show`, `git diff`, `git blame`, `git ls-files`, `grep`, `egrep`, `fgrep`, `rg`, `echo`, `printf`, `cat`, `cd`, `head`, `ls`, `pwd`, `tail`, `cut`, `tr`, `sort`, `uniq`, `wc`) may name `cargo` in its arguments, as in `git grep 'cargo build'`, when the command holds no expansion, redirect (other than `2>&1` and `2>/dev/null`), comment or brace outside quotes and uses no option that runs another program (such as `rg --pre`, `rg -z` or `--search-zip`, `sort --co`, `git grep -O`, git `--ext-diff`, `--textconv`, `--show-signature` or a `%G` format), assigns a variable (`printf -v`) or writes a file (git `--output`, abbreviated or not, `sort -o` or `--output`, or a `uniq` file operand: `uniq` takes only options, so it reads piped input). Every command in the call, not only in a pipe or group, must be one of these or a plain cargo form. Quoted text given to anything else, such as `sh -c 'cargo build'`, is still refused. Any other command that mentions `cargo` is refused before it runs, so a build never reaches `tools/build-slot.sh`. The exceptions are one build-slot form per seat: the `reviewer` seat may run the lane form `tools/build-slot.sh review-<name> cargo test ...`, and the `verifier` seat `tools/build-slot.sh verify-<name> cargo test`, `cargo check` or `cargo build`, each past the lane shell with no redirect or pipe in the command (whether the slot then runs that build is the slot's own decision). A read-only lane may also run pure git reads, such as `git status`, `git log`, `git show`, `git diff`, `git merge-base`, `git cherry`, `git ls-remote`, `git show-ref`, `git name-rev`, `git blame`, `git shortlog` and `git patch-id`. It may also run `git reflog` (bare, `show` or `exists`), `git branch` with `--contains`, `--no-contains`, `--merged`, `--no-merged`, `--points-at`, `--format` or `--sort` (a value flag given without `=value` whose next word starts with `-` is refused, so `git branch --format --list name` cannot create `name`), `git symbolic-ref NAME`, `git config` with `--get*` or `--list`, and `git tag --list`. `git reflog` takes no option name holding a quote, and a word holding `<` or `>` refuses any of these five read forms unless it is an exact output discard (`>/dev/null`, `2>/dev/null`, `1>/dev/null`, `&>/dev/null`, `2>&1`, `1>&2` or `>&2`), because `git branch --format </dev/null --list x` created `x`; a command after `&>` is also judged as a POSIX sh would run it. Git is judged when `git` is the command word, or a word of a command that could run it, after bash's quote removal, so `"gi"t` and `g\it` are `git`. Behind `xargs`, git takes arguments from stdin that cannot be read, so it is refused unless its op is a read-only one. A `git` word is data only in a line whose every character is an ASCII letter, digit, `_`, `.`, `/`, `-`, `=`, `:`, `,`, `@`, `%`, `+`, `~`, space, tab, single or double quote, `;`, `&`, `|` or `>` (so no `$`, backtick, `#`, newline or `<`), made only of data commands (`echo`, `printf` without `-v`, `grep`, `egrep`, `fgrep`, `head`, `tail`, `wc`, `cat`, `ls`, `cd`, `pwd`, `true`, `false`, `cut`, `tr`, `uniq`, `sleep` and `:`, not `test` or `[`), plain assignments (other than `PATH`, `IFS`, `BASH_ENV` and `ENV`) and output-discarding redirects (`2>&1`, `1>&2`, `>&2`, `2>/dev/null`, `1>/dev/null`, `>/dev/null`, `&>/dev/null`, or `>` or `2>` followed by `/dev/null`), with every command on the line one of those data commands (so a pipe, `&&` or `;` joins only data commands, and there is no substitution or comment). A `$` command word is judged as git, so only a git read may follow, unless the line makes its program certain: the line is only exactly one plain assignment, then `;`, `&&` or a newline, then one command, with nothing piped from it or following it, whose first word is `$NAME/literal/path` or `${NAME}/literal/path` (for example `B=/opt/bin; $B/frank daemon status --json`), where the last path part is not `git`, `git-*` or a program that runs another program, and every argument is literal and names no runner or `git-*` (a literal `git` argument is left to the git judgement). When the program is not certain, the words after the `$` command word are judged as git's: a git read passes, and anything else is refused with a message saying the program cannot be read. That covers a bare `$NAME`, a second `$` command on the same line, a pipe such as `| head` after the command, and a quoted or escaped argument. A write lane's shell likewise refuses `git switch`, `git checkout`, `git merge`, `git commit` and `git reset` when the command's target resolves inside the main worktree (`git -C <main> commit`, `cd <main> && git switch <branch>`, or a bare such verb after `cd`ing into the main checkout): that would mutate the root chat's checkout and branch. The refusal names the lane's own worktree to run the command in. Reads in the main worktree (`git -C <main> status`) and the same verbs in the lane's own worktree are unaffected. For a read-only seat, the safety gate also refuses a `bash` command that runs a sqlite3 dot command `.shell`, `.system`, `.output` (to a file other than `stdout`) or `.once`, or that gives an integer variable (`declare -i`, and its `typeset`, `local`, `export` and `readonly` family) a value holding a command substitution. Neither the shell guard nor the safety gate refuses a plain file write by a program such as `touch`.

In a read-only lane's shell, a `git` word on a line is data only when every command is a literal data-only program (`echo`, `printf`, `grep`, `egrep`, `fgrep`, `head`, `tail`, `wc`, `cat`, `ls`, `cd`, `pwd`, `true`, `false`, `cut`, `tr`, `uniq`, `sleep`, `:`). Quoted text is judged as the shell uses it: single quotes are data, and double quotes are data except command substitution and backticks. `$?` and plain `$name` arguments are data. Arithmetic, other `${...}` forms, `$'..'` and `printf` with an expansion are not. Anything else is judged as git. The words after a git op are also judged with each parameter default (`${v:-word}`, `:=`, `:+`, and the forms without the colon) written out, both as its word and as nothing, and each brace list as all its alternatives one after another, as bash passes them, so `git diff ${e:---output=x}`, `git diff --{output,x}=y` and `git diff -S {x,--output=y}` are refused as the `--output` bash makes of them, while `git log ${N:+-n $N}` and `git log -- src/{a,b}.rs` run. Past 256 readings (nine defaults on one git op), or past 512 KiB read and written over one command, the line is refused and the refusal says it has too many readings. Three forms bash turns into a writing option are known limits and still run: a `}` kept inside a list (`{--output=x},y}`), a blank inside a `${...}` inside a list (`{${e/ /x},--output=y}`), and a line continued between `$` and `{`.

A lane started for a seat that an enabled `[experiments.NAME]` names runs one arm of that experiment, and `frank lane list --json` shows its `experiment`, `arm` and `plan`. A lane with a parent takes the arm of its top-level job, the highest ancestor that is not the main chat, so every writer under one job runs the same arm; a lane with no such ancestor takes its arm from its own id. A revived lane keeps its origin's arm. [docs/settings.md](settings.md#experiments) has the table.

The daemon records each lane's trigger (`person`, `schedule` or `pool`) once at spawn in `triggers.tsv`, one `lane<TAB>trigger` line each, beside `lanes.tsv`. The lane's session header carries it as `trigger`. [docs/usage.md](usage.md#grouping) says how `frank usage --group-by trigger` reads it.

## When a placed spawn is refused

A placed spawn is a lane launched with a machine. A full machine refuses it, and so can the two checks below.

A machine's `[machines].slots` counts the lanes its last roster poll shows running, the lanes this daemon holds there that the roster does not list, and each spawn this daemon is still placing there. A spawn takes its place when it passes the slot check and keeps it until its lane row names the machine, so spawns that arrive together cannot all pass. With `remote.fallbackLocal` on, a spawn that finds only such places filling the machine is not refused yet: it probes the machine, runs here if the machine does not answer, and passes the slot check again if it does. A check that fails after that, or `remote.fallbackLocal` running the lane here, frees the place at once. A full machine refuses with `busy`. That is this daemon's own refusal, not the machine's, so it starts no `remote.refusalCooldownSecs` cooldown.

A lane that `remote.autoPlace` placed runs on this machine under its own id when the peer does not take it: the base push or the first spawn is refused, or nothing was sent when the lane is written off. A lane sent to a machine by name fails there, and a lane the peer may have accepted is never run here. [How Frank works](how-frank-works.md#remote-lanes) has the rule.

At or over the load ceiling, `remote.autoPlace` can send a read-only lane to a peer at its review head or, with none, the checkout's `HEAD`. An unpushed head keeps it here, except that a read-only lane with no review head moves when its checkout's `HEAD` equals the placed base, as a recognized lane worktree's `HEAD` does (`<lanes root>/<id>/wt`). A placed write lane starts from the fetched tip of the placer's checkout's default branch on its remote, or at `HEAD` when the checkout is a recognized lane worktree (`<lanes root>/<id>/wt`, a linked git worktree). Outside a lane worktree, a write lane whose default-branch base cannot be fetched is refused; it never starts at `HEAD`.

For either lane, the sender replaces each brief path tracked in the start commit that names the lane's target repository (the `origin` the peer resolves, the repository `frank host status` probes for the cwd) with `@__FRANK_REPO_ROOT__` plus its path relative to that repository's root (the bare marker for the root itself, and `file:@__FRANK_REPO_ROOT__/percent-encoded-relative` for a `file:` URI). A path of another repository stays local, since a peer's mapping string does not prove that repository's contents. The peer runs the lane in its allocated worktree at the selected commit and resolves the marker to that worktree root (`file://` plus the percent-encoded root for URIs), leaving cwd-relative inputs unchanged, so paths point there whichever checkout the peer maps; a translated `repo:` line naming the root becomes the worktree path. When the worktree root contains spaces and the lane's cwd is inside the worktree, plain marker paths resolve to `.`, `./name` at the root or relative parent segments (`../name`, `../../name`) from a mapped subdirectory, never inserting shell quotes; only from outside the worktree is the absolute root shell-quoted. The stored durable lane context is resolved at admission too, so a resumed or continued lane prompt carries the peer worktree paths and no literal marker. Any legacy stored markers in durable context are also resolved for an in-place resume, wake, or manual revive (unpinned or pinned). This holds for a read-only lane as for a write lane. Clean tracked code in the daemon's own lane worktrees (`<agent>/lanes/<id>/wt`) can move; other files in the live agent folder (databases, lane tmp, untracked or ignored files) do not. A brief that needs local-only work, including uncommitted, untracked or gitignored files, keeps an auto-placed lane here. A path written `file:/abs/path` or `file:///abs/path` is recognized, and a named symlink (dangling or to a directory) or a quoted path with spaces is the named path. A spawn sent to a named machine is refused with `dirty_tree`, which names the path, only when a named path is uncommitted repository work: a tracked or staged change, or an untracked file git does not ignore. Any other named path, including a git-ignored file, does not stop it; the peer's brief says each git-ignored file is not in its checkout. A placed spawn whose fetch fails is refused too; it never falls back to the last fetched tip or `HEAD`. The daemon takes the default branch tip without a fetch of its own when the checkout's `FETCH_HEAD` records only a fetch of the same branch from the same remote less than 10 seconds ago and the tracking ref still names that commit. Spawns that need that fetch while one for the same checkout and branch is already running wait for it and start from its tip, so spawns that arrive together fetch once; this holds for lanes on this machine too. A spawn does not join a fetch that began 10 seconds ago or more, and when the fetch it waited for fails, it fetches for itself. `frank lane spawn --write` fetches for its brief check, so a local spawn fetches once. Each remote git command of an allocation — a base fetch, the default-branch fetch and `ls-remote` — stops after `task.claimPushTimeoutSecs`, whether or not `task.claimPush` is `true`, and the daemon kills its process group at the limit. A named base whose fetch stops at the limit fails the lane; a default-branch fetch that stops at the limit falls back as any failed fetch does.

The git commands that talk to a peer machine — the push of the base commit, its `ls-remote`, and the fetch of the finished lane's commit — use the same setting as a deadline on silence: the daemon kills the process group once the command has printed nothing for `task.claimPushTimeoutSecs` seconds. A push and a fetch run with `--progress`, so a big transfer that moves keeps printing and is not cut however long it takes, while a peer that accepts the connection and then stalls prints nothing. A push or `ls-remote` that stops this way counts as a broken connection, not a refusal: it is tried again with the same backoff, and after `remote.unreachableGrace` seconds of failures the lane fails as `unreachable`. After a failed push the daemon asks the peer once with `ls-remote` whether the base arrived, so a stalled peer can take twice the setting. A fetch that stops this way is retried as any failed fetch is, and its last error is on the lane.

At hand-in the placing machine pushes a placed writer's head to `origin`, non-force, as `frank/lane/<id>` (`<id>` is the lane's id on the machine that ran it), so the writer's brief tells it to commit and not push. A failed push does not fail the hand-in: the lane stays `completed` and its row's error holds `push failed: <error>`. A lane that ended any other way keeps its own error, and its failed push is only logged.

The spawn is also refused when the machine it is placed on cannot read a credential for a model the lane walks. The refusal starts with `cannot read a credential for the models` and names those models. A model that machine has no row or login for goes through the relay when the machine is a relay peer (its `[machines]` row sets `relaySocket`). Without the relay, or when the relay does not serve the model, it is refused for a model when that machine's own `models.toml` has no `[[models]]` row for the model id, which the message names with the file to add it to, and for a model whose provider has no credential there. The credential comes from an account row in that machine's `accounts.toml`, from a login file under the `authDir` setting, or from the model row's `credentialCommand` in its `models.toml`. A provider that is switched off also gives no credential, and `frank provider on <id>` switches it back on. On a relay peer, a relayed model needs no credential there, but a dead relay can refuse the spawn: when the relay socket does not answer and no model of the chain works without it, the refusal names the relay. A placed lane resolves its credentials on the machine that runs it, not on the machine that placed it. That machine reads its own agent directory's model catalog, the shipped rows with its `models.toml` overlaid on them (`crates/frank-ai/src/catalog.rs#load_merged`), and its `accounts.toml` and logins. The placing machine ships its locally held shared logins (every eligible stored login, unfiltered) and sends the model ids, but no key files, and the role models and levels sent with the agent carry no credentials, so fix the row or the credential on the machine that runs the lane.

## When a BLOCKED yield is handed back

A seat that has the `task` tool cannot end a unit with a `BLOCKED` yield while the unit still owes work. The `yield` tool returns a tool error the model reads, and the child may yield again. Four cases are checked in this order, and the first that holds is the one refused:

1. `running-children`: a child of the lane is still running. Wait for it with the `task` tool's wait.
2. `review-fail`: the newest completed reviewer on the head returned `FAIL` and the `task` calls that launched a reviewer are fewer than `reviewRounds` of the brief's `priority:` level (the `[priority.<level>]` table; no `priority:` line reads `normal`; 0 rounds never refuses). Fix each finding, gate, and review the new head.
3. `unreviewed`: the lane may commit, the head is gate-green, no reviewer ran on it, and HEAD holds a commit outside trunk that the lane's start commit does not hold, which this job made. A read-only lane cannot commit, so it owes nothing here; a head that holds only its start commit or commits already on main owes nothing either. A writer with no recorded start commit (a shared checkout) counts every head outside trunk. Launch the reviewers and the verifier.
4. `no-message`: the seat has the `hub` tool and the lane has sent no `hub` message since its newest accepted `yield`. The refusal states the `take_named_default` rule: a reversible choice (a design choice, a scope question, a default the unit can name) is not a `BLOCKED`; the unit takes its named default, records it on a `Decisions:` line in its report, and finishes with READY or ROUTINE. Only a real user-only choice (money, a missing credential, deleting data, force-push, or a message outside the run) waits for the answer, after one `hub` message (`op` `send`) to its parent, or to `root` when it has none, as a queue item carrying the question, the options and the default it would take. A seat without the `hub` tool is never refused for this.

A `BLOCKED` yield with none of those owed is accepted as the lane's report, whatever text follows `BLOCKED`; no reason class is required. A head already in trunk is accepted after the running-children check and before the owed cases, and a case refused twice lets the next `BLOCKED` through.

The git calls that read the lane's head, trunk and worktree status for a `BLOCKED`, `ROUTINE` or `ALREADY-FIXED` yield are bounded by the same fixed limit of 300 s per call as the settle's (see [Settle leftover commit](#settle-leftover-commit)). A `BLOCKED` yield reads the lane's HEAD once, before the review check, for every seat with the `task` or `hub` tool; when git does not start, runs past the limit or dies on a signal for that read, the yield is refused at once as a case of its own, `git-unread`, with the command and the folder in the text; a git that does not start or runs past the limit while the review check asks whether trunk holds the head is refused the same way; a `ROUTINE` or `ALREADY-FIXED` report is refused as if the check had failed.

The daemon also reads a `BLOCKED` verdict from the line after one leading `Playbook:` line.

An accepted `BLOCKED` report always posts a `Lane <id> stopped BLOCKED` inbox item. The item of a `task` child whose parent lane or chat is live is not urgent. When a turn of that parent ends normally after it took the child's result, the daemon answers the item `read by its parent <id>`, once: an item a person reopens stays open. A turn that is cancelled, fails or is cut off closes nothing, and neither does a daemon restart. A parent lane that ends with the item still open (settled, cancelled or failed) makes it urgent, and so does a daemon start that finds no parent coming back. Every other `BLOCKED` item is urgent from the start and stays open until a person answers it. Once its lane can no longer take a message, the daemon dismisses that open BLOCKED item out of NEEDS YOU; the report stays readable in its unit and Done history, and a refused-landing notice or generic lane report stays as posted.

## When a waiting parent is woken

A yield seat that ends its turn without a `yield` while its children run stays open and waits. The daemon starts its next turn:

- at once when a message or a finished background job waits for it;
- at once when a child result waits and no child runs any more;
- while other children still run, when `lanes.childResultWaitSecs` (default 60) have passed since the first undelivered result. The check runs on each child settle and every `lanes.childReapPollMs`, so the wake comes at most one poll late. `0` turns this off: results then wait for the last child.

A parent that would otherwise settle is held for hub mail it has not read, including a child's report posted to its inbox while its turn ran; one wake delivers every unpointed message once, so mail already read with `hub inbox` or a child result already taken by `task wait` is not delivered twice.

Each wake turn delivers every result waiting at that moment, once, so children that finish close together cost one turn. The next period starts with the next result. A woken parent that ends its turn again without a `yield` goes back to waiting for the children that still run; it gets no nudge while a child runs. A parent that has yielded is held instead, and its children's results wake it only when none of them runs. A parent inside a `task` call with `wait` has not ended its turn, so none of this applies to it. A root chat has no such wait: each child result starts a turn as soon as the chat is idle.

An idle root chat is woken once for a burst of children. After a child result lands while other children of the chat still run, the daemon waits for 2 seconds of quiet, started again by each new result and at most 10 seconds in all, then one turn delivers everything that waits. It does not wait when no other child runs, when a result failed or is `BLOCKED`, when urgent mail or an ask answer waits, or when you send a line: the line's turn takes the results. The wait claims nothing, so a daemon that stops inside it delivers the results after the restart. These times are fixed, and `lanes.childResultWaitSecs` does not change them.

## When a yield seat is nudged

A yield seat that stops without calling `yield` gets a nudge, with the text `You stopped without calling yield. If your work is done, call yield with your result. If it is not, carry on with your next step.` (`YIELD_NUDGE` in `crates/frank-daemon/src/lanes/runtime.rs`), then its own last message quoted as context. When that stop follows a retryable rejected `yield`, the nudge also quotes that exact refusal, which names the accepted openers; an ordinary stop with open todos keeps this existing `YIELD_NUDGE` and last-message nudge. A first stop whose text is accepted as the report (see [A lane that stops without yield](#a-lane-that-stops-without-yield)) is not nudged. A stop whose last line is a verdict line gets no nudge. A seat that declares an `output` schema, and any first stop that does not meet the conditions above, is nudged.

The nudge is sent again only when the seat made new tool calls since the previous nudge, up to `lanes.yieldNudgeRearms` more times (default 1, so at most two nudges). A seat that stops idle, or has used up its re-arms, settles `failed` with `ended without a yield`, unless its last text is kept as its report. Each nudge writes one `frank-daemon: lane <id> yield-nudge attempt=<n> tools=<n> remaining_rearms=<n>` line to the daemon log. `lanes.yieldNudgeRearms = 0` sends one nudge only.

When the daemon refuses a `yield` hand-in for its opening word, it logs `frank-daemon: lane <lane> seat=<seat> yield refused: first word "<word>"`. `<word>` is the first word of the report's first non-blank line, after masking, cut to 32 characters. For a bare `yield` (an empty payload, or a blank report), only the first line of the text it judges is read, so a blank first line logs an empty word. The report text is never logged.

An accepted `yield` (one whose result is not an error) is kept even when another tool in the same tool batch started after it: the lane settles with that result and is not nudged. A `yield` that returned an error still does not settle the lane.

## A hand-in with open todo items is sent back

`TodoReminder` (`crates/frank-runtime/src/todo_reminder.rs`) answers an accepted `yield` whose lane still owes its todo list: a pending or in-progress item, an item dropped or blocked without a checked report, or no list at all when the brief names a playbook. The answer is a `<system-reminder>` tool error naming what is owed and the reminder attempt (`todo.remindersMax`, default 3); the turn continues, and the handed-in report is held for the daemon until the run settles. Once the cap is spent the hand-in is accepted and the lane settles `failed` with what is owed named. A bare `yield` and every other call of its reply run before the check, so a `todo done` in the same reply as `yield` counts. Role report text tells seats to close the list before handing in.

## A READY report runs the project's ready check

When `task.readyCheck` names a command line and a lane that may commit yields a report that opens `READY <sha>`, the `yield` tool first runs its git and gate check. Once that check accepts the claim, the tool runs the command with `sh -c` in the lane's worktree, with a limit of 60 seconds. The setting is empty by default, which turns this off.

Exit 0 accepts the report. If the passing command printed lines that start with `FLAG `, they are appended to the report under `yield: the ready check passed and flagged (advisory, a person decides):`, at most 20 of them and then a count of the rest. They show in `frank lane show <lane> --report` and in the result sent to the parent, and the lane gets no further turn for them; the yield result marks such a report `details.yield.ready_accepted_over: 0`, no refusals. Nothing else a passing command prints is shown.

Any other exit refuses the yield with the command's output, and the lane may fix the fault and yield again. After `judge.checkRetries` refusals (default 1), the next failing yield is accepted with the failure text appended to the report. The report keeps `READY <sha>` as its first line, and the line `yield: READY accepted over a failing ready check after N refusal(s):` with the command's output shows in `frank lane show <lane> --report`, on the lane row and in the result sent to the parent; the yield result marks it `details.yield.ready_accepted_over`. A command that is missing (shell exit 126 or 127), cannot start, is killed by a signal or runs past the limit never refuses: the report is accepted with one line saying so.

Read-only seats and `ROUTINE`, `BLOCKED` and `ALREADY-FIXED` reports never run the command. Text that a lane stops on without calling `yield` is not checked.

This project sets the command to `bash tools/ready-writer-check.sh origin/main HEAD`. The script makes three checks that can fail: the `Source:` line of each commit that changes a source file, docs drift, and the principle-rule triggers when the diff touches them.

For a write lane with its own worktree the daemon records the commit the worktree started at (`start_head`) and passes it to the yield tool, which exports it to the command as `FRANK_START_HEAD`. The script judges from it in place of `origin/main` when `origin/main` does not hold it, so a lane started from a lead's unlanded batch is not refused for the batch's commits, nor for trunk commits it merged later. A lead that started on the trunk, and the gate, still check the full range. A run with no recorded start head (a shared checkout, or a lane row that recorded none) checks from `origin/main`.

## Settle leftover commit

At a write lane's settle, the daemon saves whatever the lane left uncommitted in its worktree as one commit, subject `WIP: uncommitted work left when lane <lane> settled`, leaving out `target.partial.*` output and `lanes.settleExclude` globs. Tracked changes always go in; `.frank/` never does. With `lanes.pushOnSettle` on, the settle pushes `frank/wip/<lane>` to `origin` only when that ref holds a saved commit (written now or by an earlier save), and a failed save still tries that ref. Under approval mode `project` the settle pushes neither ref. Each git call of the settle and revive branch pushes may run `task.claimPushTimeoutSecs`. It runs in a process group of its own, and a call past that limit ends the whole group, transport helpers such as `git-remote-https` and `ssh` included: SIGTERM, then SIGKILL after at most 800 ms. The call's output is read while git runs and for at most 800 ms after git ends, so output larger than a pipe buffer does not stall git, and a helper that outlives git and holds the pipe (a credential cache daemon, an ssh master) is left alive without holding the settle. A daemon that stops or reloads mid-call does not end the group, so a running push still finishes; after a stop nothing applies the limit to it. The git calls that save the leftovers, check a folder for unsaved work and replay a saved change run the same way with a fixed limit of 300 s. A call past it, or one whose output was cut short, is a failed call and never an empty answer: a save or check that fails keeps the worktree, and a replay that fails keeps the wip ref.

The commit always goes on `frank/wip/<lane>`, never on the lane's branch, gated or not: the branch moves only by the lane's own commits and by the gate, so no settle can put an unreviewed commit on it. Its parent is the wip ref's tip, or the lane branch's tip on the first save; a detached-HEAD commit the lane made past the branch becomes the parent instead, with the wip tip kept as a second parent so no earlier save leaves the ref. When the snapshot's tree includes branch-tip commits current at that save that no parent already holds, the current branch tip joins as a further parent -- only when HEAD itself is or descends from that tip, so a detached snapshot never claims a branch that advanced separately -- so a revive's merge-base includes it and a later branch deletion of a file it added is not read back as a saved addition. The roster row keeps naming `frank/lane/<lane>`, the lane's branch, and reads its head from the branch ref, which a settle never moves; the action line names the wip ref that holds the saved commit. A computed `READY <sha>` naming the worktree's pending detached HEAD (full or abbreviated) is backed before auto-land, not only after the wip save: when the gate check recorded a verdict for that sha (green or not), the lane branch is pointed at it before the lander runs, so the lander's exact-sha branch lookup finds it. The branch moves only forward, only to that sha, and the wip save still parents whatever HEAD then holds. The check re-runs after the save against the sha credited before it, not whatever HEAD then holds; a save that failed, a child that moved HEAD off the credited commit before the save, or a later lander report that superseded the claim leaves the claim marked unbacked. A failed save is charged to the lane's row instead of escaping as a log line: the row names `frank/wip/<lane>` and the failure, and a wall-capped lane's handover names that ref (never the lane branch) for a failed as well as a landed save. A wall-capped lane's handover names the wip ref and its commit when a save happened, and the settle push publishes that ref to `origin` alongside the lane branch.

A revive replays the revived lane's whole saved change (`frank/wip/<revived lane>`, not the new lane's) into its fresh worktree: a synthetic commit carries the wip tip's tree on the merge-base of the successor's HEAD and the wip tip, and `git cherry-pick --no-commit` of it merges three-way against the successor's base, so tracked deletions land on disk as well as in the index, a base that moved past the saved tip keeps its later commits, and accumulated saves across several settles and a detached-HEAD commit past the branch all replay, not just the tip's first-parent delta. The wip ref is dropped only after a clean apply and only once the successor is admitted, compare-and-delete on the exact sha read, so a newer save made while the revive ran keeps its ref, the revive still reports clean, and a spawn refused after allocation leaves the ref for the retry. A conflict is read from the unmerged index (`git ls-files -u`; `--no-commit` writes no `CHERRY_PICK_HEAD`), leaves conflict markers in the tree and the ref in place, and the lane is told so in its first message with the exact-sha compare-and-delete for its cleanup; any other apply failure aborts the allocation with the ref intact. A rebuild marks its lane dir (`.wip-rebuilding`) BEFORE the checkout is added and clears the mark only when the replay finishes, and records the applied `(lane, sha)` in the lane dir (`.wip-applied`) instead of dropping the ref, so a resume — including one after the daemon died mid-replay or a spawn refused after allocation — never reuses a half-built checkout without its saved work and never loses the ref before admission; the next rebuild deletes the marked dir and replays from the still-present ref, and a resumed lane consumes the recorded ref once admitted and reads a conflicted replay's note (`.wip-note`) in its first message.

An allocation that fails after `git worktree add` (a checkout that cannot read an object, or a saved change that will not apply) undoes what it made: the worktree and its registration, the `frank/lane/<lane>` branch, and the lane directory when the allocation created it. Nothing is saved, because no lane ran there; a revived lane's `frank/wip/<revived lane>` ref stays. A `git worktree add` that itself fails removes the lane directory only when the allocation created it: a directory that was already there, with its files, and an existing branch stay.

The retire sweep keeps a lane's folder while a lane working in it still goes on: running or held for a child's wake run, or a held restart casualty that will be resumed (`max(lanes.casualtyKeepSecs, lanes.worktreeKeepHours)`). It is the test the sweep puts to the lane itself (`Orch::goes_on`, `worktree_due`), checked by `tests/lanes/held-lane-wait.sh`.

A revive keeps the old lane's worktree and branch under the new lane id. The revived row copies the old row's branch and cwd and reuses that worktree; when the worktree was reclaimed, it is recreated on the old branch with no new branch cut. This reverses the 2026-12-09 decision recorded in the owner's decision log ('A revive makes a new worktree and branch'), because children of revived lanes edited trees that nobody lands from (three revived lanes on 2026-12-17).

Untracked files a project ignores never enter the commit: sqlite sidecars (`*.db-shm`, `*.db-wal`) under `tests/bench` are ignored by `tests/bench/.gitignore`, so a benchmark database opened in a worktree leaves no stray the settle would save.

## Settle commit of claim repos

At a lane's settle, for each repo in `task.claimRepos` that is a git work tree, the daemon commits the changes the lane left uncommitted on the repo's checked-out branch. The commit subject is `vault: uncommitted changes at lane <lane> settle`. This runs for every lane, read-only ones too.

The commit leaves out a path under a directory named in `task.claimSkipDirs`, and a file larger than `task.claimMaxFileMb` mebibytes. A path that is a symbolic link, or sits beneath one, is left out as well, because git refuses a pathspec that reaches through one. Skips are summarized to the daemon log, never logged per path: one `vault skip` summary per skipped dir per settle, carrying that dir's unique path count, plus one aggregate count summary each for paths through a symlink and paths over `task.claimMaxFileMb` mebibytes, when any were skipped. A skipped path that was already staged is unstaged. Each distinct commit failure is logged once per daemon run, however many lanes settle after it.

A commit that fails is logged as `vault commit: <error>` and never fails the settle. The daemon pushes the repo to `origin` only when `task.claimPush` is `true` and the repo is ahead of its upstream or has none. With `task.claimPush` off, the commit stays local and the daemon logs `vault push off`.

## The READY notice

On the `task.autoLand` path, when a writing child settles with a `READY <sha>` result and its claim is `Final`, the root chat's task settle sends the hub agent id or name that `task.readyNotify` names one hub message: `READY <branch> <sha> lane=<lane> parent=<parent>`, where `<branch>` is `frank/lane/<lane>`. Empty `task.readyNotify` turns the notice off, and a send the hub refuses or leaves undelivered is logged once without changing the child's result. The notice hands the branch to a standing lander; the daemon lane landing still runs `task.landScript` at a top-level lane's settle.

## settle_reason on the lane facts row

`lane_facts.settle_reason` records why a lane ended. Its values are `cancelled`, `budget`, `bad_replies`, `ended_without_yield` and `restart_killed`, classified from the typed `LaneOutcome`; a lane that completes normally, or ends with no cause, keeps it empty, and the first non-empty value is kept, so a later settle does not overwrite it (`crates/frank-archive/src/session_archive/lane_facts.rs`, `crates/frank-daemon/src/lanes/settle.rs`). The turn settle writes it only for a top-level lane (depth 0) that the worker claimed and that did not carry an earlier result, so a depth-1 child's row gets none there; a top-level lane cancelled while its turn runs writes `cancelled` (`crates/frank-daemon/src/lanes/runtime/turn.rs`). A top-level lane the restart stops with no handover writes `restart_killed` from the restart-casualty settle (`crates/frank-daemon/src/lanes/runtime/resume.rs`). Cancelling a lane parked in a provider outage, through `cancel_parked`, writes `cancelled` for any parked lane whatever its depth (`crates/frank-daemon/src/lanes/runtime/control.rs`); a row the restart refuses to resume (`give_up`, `NOT_RESUMED`) writes none.

`lane_runs.state` is written at settle for every seat, in the same step as the roster settle, not only for the reviewer seat, so the archive row does not stay `running` until the next archive pass (`record_settle_state` in `crates/frank-daemon/src/lanes/settle.rs`). A lane with a transcript and no row yet gets a stub one there: `session_id` `lane:<lane>`, with its transcript, workspace and start. A later pass keeps the settled state over a `running` snapshot only when that snapshot was taken no later than the settle and its transcript ends by then; a pass that starts after the settle, or a transcript written past it by a revive, writes `running` (`crates/frank-archive/src/session_archive/lane_run.rs`). A lane with no transcript gets no row here; the pass writes it from the lane's record. An archive
pass also closes a stored `running` `lane_runs` row whose transcript is gone: when a `lanes.tsv` or
`lanes-archive.tsv` record for the lane has settled, the row takes that record's state and error via
`lane_run_from_record`, and when no roster record names the lane at all, it is stored `failed` with
an error that the transcript is gone. A row whose roster record still reads `running` or unknown, or
whose transcript is present, is left alone.

Spawn and settle facts go through one writer thread per archive. A locked archive keeps the batch in arrival order and retries every 100 ms until it is written. The queue is bounded at 65536 items; when it is full, the submitter waits up to `sessionSearch.archiveBusyTimeoutMs`, then drops the facts with a log line. On a reload, a handover or a normal stop the daemon waits up to `sessionSearch.archiveBusyTimeoutMs` for queued writes and logs the number still queued; those are lost when the process image is replaced or exits. A forced exit does not wait. Kept writes live in memory only.

## Archive provenance: a row's turn source

Every `session_messages` row carries its turn source in `provenance`: `typed` for a message the user typed, `injected` for a user message in a child session file (a lane's transcript, where the parent wrote the message; fixed, no config key), `mail` for lane mail (`<mail-pointers>` text, as a user message or a `background-task` custom), the customType for a delivered result (`background-task`/`background-job`/`advisor`), and `unknown` before any trigger. The turn source a file's last entry continues is kept per file in `archived_file.turn`, so an appended entry labels its rows as a full read does, including after an unstored trigger such as a context figure or a reminder. Assistant and tool rows inherit the current trigger's label until the next trigger, so joining `usage_events` on the assistant entry attributes cost to that trigger. One exception: a typed row whose pre-reply line was stripped keeps the pre-reply entry id there instead — the ask record reads a non-NULL provenance on a `user` row as pre-reply-checked, and its checked-wins upsert is unchanged. Query: `select role, provenance, count(*) from session_messages group by 1, 2`.

## What the role text tells a lead, an explorer and a writer

- A `lead` runs its pre-flight list before every `task` call: a `metric:` line on every writer brief that keeps the full brief rules (a type with a row in `task.seatPlaybooks`, a default playbook, or `factory.enabled` on; a helper type with neither needs only a `Done when` line) (`metric: <id> up` or `down`, or `metric: none <observable of at least a few words>`), `# Target` paths in the lane base or marked `(new)` (never a `/tmp/...`, `~/.frank/agent` or vault path), backticked acceptance commands of more than one word with no placeholder and with every named repo path present in the lane base or marked `(new)`, no `model`, `effort`, `preset` or `reviewers` on a child, the lane registry and `git merge-base --is-ancestor <sha> origin/main` check before launching (or `touches-again <lane-id>` / `supersedes <lane-id>` in the goal to relaunch deliberately), answers to a child's question read from its inbox while children run, and lead-decided rulings recorded with their reason in the yield.
- An `explorer` is a read-only seat: its sandbox refuses writes (including under `/private/tmp`), `git fetch` and `git merge-tree --write-tree`; it uses `git show origin/main:<path>`, `git log`, `git diff`, `frank sessions query --readonly`, `read`, `grep`, `find`, `ls` and `lsp`, and reports the gap and the command it would have run rather than stopping when it needs a refused command.
- A writer seat asks its parent lane, not the root by hub: it puts the question and the default it will take in its report, and where its seat lists the `hub` tool also sends it to the parent lane and calls `hub wait` once with a timeout, then acts on that default and records it in its report.

By default a local read-only lane gets no worktree: it reads the checkout it was launched in, a unit's worktree or the root's checkout, as it stands. When a checkout that is not a lane's own worktree is behind the remote default branch as last fetched, the lane's first message says by how many commits; nothing is fetched to find out. Its own scratch dir is `<lanes root>/<lane id>/tmp` (`FRANK_SCRATCH`, and the lane `TMPDIR` before a scratch-write sandbox overrides `TMPDIR`), created before the lane runs and removed at settle; a lane resumed after a daemon restart or reload gets the same dir and variables back (recreated empty if it is gone), and the dir is still removed at settle. A read-only lane's `CARGO_TARGET_DIR` is `target` in that scratch dir; a write lane's shell has none, not even one the daemon inherited, so cargo builds in the `target` of the lane's own worktree, or of its parent's checkout when it has none. No lane builds into the warm target (`lanes.warmTargetDir`). Every lane gets this existing `FRANK_SCRATCH` folder of its own, including a write lane in its parent's checkout and a lane outside every repository. In a lane, the `scratch` root of a seat's `write(scratch/**)` scope (the verifier seat) and a `lanes.scratchWriteSeats` seat's shell write root resolve to that same `<lane folder>/tmp` (`$FRANK_SCRATCH`), never the shared `tools.writeScopeRoots.scratch` or `gate.scratchRoot` parent; outside a lane, or for any other scope root name, they resolve through `tools.writeScopeRoots.scratch` / `gate.scratchRoot` as before. A scratch-write seat's sandbox may nest its `TMPDIR` under that root (`<lane folder>/tmp/tmp`), so sandbox `TMPDIR` is not always `$FRANK_SCRATCH`; a seat cleans up only files and subdirectories it created inside its scratch folder, never a shared parent. A spawn with a base commit (including a read-only lane placed on a peer) or `--isolated` gets a detached worktree, at that base or at the tip `--isolated` starts from (the fetched tip of the checkout's default branch on its remote; `HEAD` in a lane worktree or with no remote, with no note). When that fetch fails, the lane starts at the last fetched `<remote>/<branch>` tip, or at `HEAD` when there is no such tip, and its first message says so. A write lane that starts its own worktree with no base uses the same start and note. A read-only schedule fire is isolated, so it too gets a detached worktree at the landed tip. No config key selects any of this.

The daemon writes each lane a git settings file `<lanes root>/<lane id>/gitconfig` before its shell runs, and every lane shell, job, service and worker-process lane runs with `GIT_CONFIG_GLOBAL` pointing at it. The file includes the shared global gitconfig files in the order git reads them: the daemon's `GIT_CONFIG_GLOBAL` alone when it names a file that is not a lane's own, else `$XDG_CONFIG_HOME/git/config` (or `$HOME/.config/git/config`) and then `$HOME/.gitconfig` and names `user.name` and `user.email` from `gate.identity` when the project's settings set it, else from the shared gitconfig's own `user.name` and `user.email` (`docs/configuration.md`). On macOS only, the file starts with `grep.threads`, set to `tools.walkConcurrency` from the global settings (default 2), because by default `git grep` starts one thread per core and there the extra threads only use processor time. It stands before the include, so a `grep.threads` in the shared gitconfig wins, and so do the repository's own git config, `GIT_CONFIG_*` variables, `git -c grep.threads=<n>` and `git grep --threads <n>`. A `git config --global` in one lane's shell writes only that lane's file; the shared gitconfig and the other lanes' authors stay as they were. A write lane in its parent's checkout has no dir of its own yet and gets one for this file. No agent's shell carries `FRANK_CODING_AGENT_DIR`: the bash tool drops `app.agentDirEnv` from every chat and lane shell, and a lane's ready-check shell (`task.readyCheck`) runs under the lane's shell policy with it removed. Every local bash shell and eval kernel gets the running daemon's socket path in `FRANK_DAEMON_SOCKET`. A lane's shell also carries `FRANK_LANE_DAEMON_SOCKET`, which takes precedence over `FRANK_DAEMON_SOCKET` (see `docs/configuration.md`). A binary run from a cargo build folder is redirected to `$TMPDIR/frank-build-agent` when its agent dir comes only from either socket. The installed launcher passes a caller's own environment through when `FRANK_CODING_AGENT_DIR`, `FRANK_LANE_DAEMON_SOCKET` or `FRANK_DAEMON_SOCKET` is set, and pins the live agent dir only when none is.

A lane that asked for a worktree of its own never runs in the checkout in silence: when the worktree cannot be made, the spawn is refused with the reason in plain words (git's own for a failed checkout; `not a git repo: <directory>` outside a repository; ``no commit was found for `HEAD` in the repository <root>`` in a repository with no commit), for a read-only lane as for a write lane. A read-only lane that asked for none, and a write lane without `--isolated`, run where they are in a directory that is no repository, with no note. A scheduled fire and a refill launch set `isolated` themselves, so outside a repository they run where they are too; inside a repository a worktree they cannot make refuses them.

A revive of a read-only lane that had a worktree of its own (`--isolated`, a base commit or a verifier's own tree) cuts a detached worktree at the commit the old tree was cut at, whatever the checkout has moved to since. When that commit is gone and cannot be fetched from `origin`, the revive is refused (`base commit <sha> is unavailable: ...`). A read-only lane that ran in the checkout is revived in the checkout. The lane row's start head records that a reader had a tree; for a row an older daemon wrote without one, the `.detached` marker in its lane directory does, so such a row whose lane directory is already retired is revived in the checkout.

A daemon restart follows the same rule under the lane's own id: a lane it left running (and one `frank lane revive --batch` continues) gets a gone tree checked out again, detached, at its recorded commit, and is told so. When that commit is no longer in the repository, or none was recorded, the lane is not resumed and its error says why (`... could not be checked out again at its start commit: base commit <sha> is unavailable in <directory>`); nothing is fetched. A revived reader's tree is its own (`<lanes root>/<its id>/wt`), while a revived write lane works in the tree of the lane it continues.

The shell of a read-only lane refuses git that writes outside its own scratch repository. Any git command whose repository resolves inside its own scratch folder (`<lane folder>/tmp`) or a folder made under a temp root runs there except a push, and the repository is read from the resolved git directory, common dir, linked worktree `.git` file and work tree (docs/tools.md). Every other git line is refused when it writes. It judges the commands a line would run and treats quoted text and heredoc bodies as data. It finds where a heredoc ends as bash does: the delimiter is one word read with quote removal and continued lines, under an unquoted delimiter a continued body line is joined before it is compared, and a `<<<` herestring is no heredoc. A git setting that can name a program is refused whether it comes as `-c`, `--config-env` or an environment variable. An assignment to `GIT_PAGER` (other than `cat` or empty), `GIT_CONFIG_GLOBAL` or `GIT_CONFIG_SYSTEM` (other than `/dev/null` or empty), `GIT_ASKPASS` (other than `true`, `echo` or empty), a non-empty `GIT_CONFIG_PARAMETERS`, `GIT_EXEC_PATH`, `GIT_EXTERNAL_DIFF`, `GIT_PROXY_COMMAND`, `GIT_SSH` or `GIT_SSH_COMMAND`, or a `GIT_CONFIG_KEY_<n>` that is not one of the names `-c` may set whatever their value (listed below), is refused when the line shows git, whether it comes as a prefix, through `env`, `export` or `declare`, or inside program text, where a harmless value is read as one word (`bash -c 'GIT_PAGER=cat git log'` runs). A line shows git when a command names `git` or `git-*`, as a word or in program text, or its program is a `$` expansion; on a line with a heredoc or a pipe, `git` named anywhere counts. For an `export` only the commands after it count. So a runner of a script file with no git word runs, as in `GIT_CONFIG_GLOBAL=/tmp/x/gitconfig python3 tests/a.py`. `rg` without `--pre` or `--hostname-bin` only prints its words, as `grep` does. A script or program that runs `git` itself is not seen, nor is a function defined before an `export` and called after it, nor a variable set by `read` or `printf -v`. The heredoc scanner also reads the `<<y` of `((1<<y))`, `a[1<<y]`, `${v:1<<y}` and of a comment (`# <<y`) as a heredoc, so it hides the lines after them. There is one exception to the data rules: a `$(...)` or backtick command written inside an array subscript `name[...]` is judged however it is quoted, because bash runs it when the value is later evaluated as arithmetic (`x='a[$(git tag h)]'; echo $((x))`). The guard reads only the text of the line, so a value assembled from pieces at run time, or read from a file or a program's output, is not seen.

A reading op is refused when it is given an option that writes a file or runs a program: `--output` (`git diff`, `log`, `show`, `rev-list`, `blame`, `shortlog` and `reflog` write the named file), and `git grep -O<pager>` or `--open-files-in-pager`, which run the pager. Every abbreviation (`--outp=x`, `--op`), a short-flag cluster (`-nO`), a quoted, escaped or `$'...'` spelling and an empty expansion inside the name (`--out${e}put`) count, alone or beside other commands, and behind `xargs` as far as the line shows the option (one that arrives on stdin is not seen). A word that is certainly the value of `grep`'s `-e` or `-f`, or of `-S`, `-G` or `--grep`, is not an option, and words after a `--` that is certainly no option's value are paths. `blame` parses its words twice, so every word of it is judged. An option that a whole expansion supplies (`$x`, `-$x`), a glob or `xargs` stdin is not seen. Also, `-O<orderfile>` of `diff` and `log` only reads. `--ext-diff`, `--textconv` and `--filters` pass: they run only programs the configuration already names. `format-patch` and `bundle` are not reading ops. Before the op, `git -c <name>=<value>` and `--config-env` are refused unless the name is `color.ui`, `core.abbrev`, `core.autocrlf`, `core.deltaBaseCacheLimit`, `core.quotepath`, `diff.mnemonicPrefix`, `diff.noprefix`, `diff.relative`, `grep.linenumber`, `http.lowspeedlimit`, `http.lowspeedtime` or `http.version`, because a setting such as `core.fsmonitor` runs any program. `-c core.pager` passes only as `cat` or empty, and not through `--config-env` or in a runner's program text. `--exec-path` is not judged by this rule. The options before the op are read as bash hands them on, so a quoted value or `--namespace <name>` does not hide a later `-c` or the op; an option word the shell would expand is refused (`--git-dir=$d/.git` unquoted), while a value of its own such as `-C $d` or a quoted `--git-dir="$d/.git"` passes.

`git hash-object` and `git archive` run in the forms that only print. `hash-object` takes `-t`, `--stdin`, `--stdin-paths`, `--no-filters`, `--literally` and paths; `-w` is refused, and so is `--path`, which picks the filter program the repository's config runs over the input. `archive` writes to stdout and takes `--format`, `--prefix`, `--mtime`, `--add-file`, `--add-virtual-file`, `--worktree-attributes`, `-l`, `-v` and a compression level; `-o`, `--output`, `--remote` and `--exec` are refused. `--format` can name a tar command that the repository's config runs (`tar.<format>.command`), the same accepted limit as `--ext-diff`. Neither runs behind `xargs`, and in a runner's program text every later dash word counts as their option. A command that is `which`, `type` or `command -v` only says where programs are, so the `git` words in it run, unless the lookup runs inside `$(...)`. These forms of `hash-object`, `archive` and the lookups run only when the whole command is plain text: it holds none of `#`, `$'`, `$"`, a backslash, a brace, `>|`, `<(`, `>(`, a backtick, `$[`, `<<`, `)-`, `esac`, `alias`, `shopt`, `extglob`, `function`, `hash -` or `()` (blanks aside), and when it holds more than one `$(`, none of those substitutions has a quote or a parenthesis. On any other command `hash-object`, `archive` and the `git` words of a lookup are refused as before. This reads the text and nothing further, so a harmless line can be refused; run the git command alone then. An unquoted `$x` or `$(...)` that expands to a writing flag is not seen.

A runner's program text is read for git words too. When a word of a command names `sh`, `bash`, `zsh`, `dash`, `ksh`, `fish`, `eval`, `ssh`, `awk`, `python`, `python3`, `perl`, `ruby` or `node`, the command is also split at every character other than a letter, digit, `_`, `.`, `/`, `~`, `-`, `=`, `@` or `:` and every `git` found there is judged, so `awk 'BEGIN{system("git tag a")}'` is refused. A read-only git op passes (`awk 'BEGIN{system("git status")}'`), and a data string such as `"git push"` in that text is refused too.

The daemon runs one `git worktree add` at a time per repository: the main checkout and its linked worktrees share the lock, while other repositories still add in parallel, because `add` reads every other worktree's `commondir` and dies on one a concurrent add has only half written. Adds made by other processes, such as the gate, are not covered by that lock, and a detached lane writes its marker files before its `worktree add`, so a daemon stopped mid-add does not leave a folder the start sweep takes for a writer's.
Filling a fresh writer worktree runs `git reset --hard` with the worker count of Git's parallel checkout taken from `lanes.checkoutWorkers` (default 4, passed as `-c checkout.workers=<N>`; 0 passes no flag and leaves Git's own `checkout.workers` in effect), while `git worktree add` registration stays serialized per repository.

When a lane ends (finished, failed, cancelled or out of budget), its whole lane folder goes anywhere inside the folder and off the daemon's main loop, unless the lane is running or held, another revived lane works in the folder, `lanes.keepLaneIds` names it, or a live process names a path in it or holds a file open under it. Reports and briefs do not keep a folder. The timed `lane-reclaim` schedule (`tools/lane-reclaim.py --delete`, every 900 s) catches what a crash or an older version left; it never strips or deletes a folder that `lanes.keepLaneIds` names, and its dry run (no `--delete`) changes nothing on disk: it prints one `STRIP <lane> <X.XX> GB` line per lane with build output it would remove, then `total <Y.YY> GB` (GB is 10^9 bytes, apparent).

When an ended lane's settle (completed, failed, cancelled or out of budget) drops its workspace, the whole lane dir goes: worktree, `tmp`, `target`, `wt/target.partial.*`, caches and every small file the lane made. A lane another lane has continued (a revive runs in the same directory) keeps the folder for that lane. At daemon start and on each 60 s retire tick, the same rule retires the folder of any ended lane not held, not a held restart casualty and not in use; `lanes.worktreeKeepHours` only extends the restart-casualty hold. A revivable lane (failed, cancelled or budget with a transcript) is revived from its branch and wip commit, not from a kept folder. The `lane-tmp` row of `frank doctor` judges only lanes that are not running (`docs/daemon.md`, Disk bounds).

An ended lane leaves nothing behind except verified bundles of unsaved work. When a settled lane's folder is retired, the lane's own `wt` leftovers are first saved to `frank/wip/<lane>` as usual (`.frank/`, `target.partial.*`, `target.purge-lock` and the `lanes.settleExclude` paths are left out), and then every git repository under the dir that holds unsaved work is saved to `<agent_dir>/data/lanes-kept/<lane>.<n>.bundle`: staged, uncommitted, untracked and ignored non-build files are snapshotted with a temporary `GIT_INDEX_FILE` and `commit-tree`, temp refs `refs/frank-kept/*` name HEAD, ref tips and stash entries, and `git bundle create` excludes every commit the project repository already holds (`^` held tips). A clone or bare repository with no stash counts as saved when the lane's project repository holds its HEAD and every ref tip under a ref of its own, so a test rig's copy whose commits the project holds produces no bundle. Each bundle is read back with `git bundle verify` before the folder is renamed aside and deleted, and the daemon log names each bundle written. Files no repository holds, such as a lane's reports, are archived to `<agent_dir>/data/lanes-kept/<lane>.<n>.tar.gz`: build output, caches and files over 1 MiB are left out, and past 16 MiB in all the largest are left out. A git or read failure, or a failed verify or archive, keeps the folder whole and logs one line with its path and reason; unsaved work is never deleted. The save and the rename run on the retire thread, never on the daemon's event loop; the next 60 s retire tick retries. A `.git` that is not a repository (no `HEAD`, `objects` or `refs`, or a `.git` file whose `gitdir:` target does not exist) is skipped. `lanes.keepLaneIds`, a held lane, a live process naming a dir or holding a file open under it (one batched in-use scan for the lane's dirs, never one per dir; a failed scan keeps them) and the dir's claim keep it whole; what is kept is retried on the retire timer. An ended lane with no successor that is not held also loses its scratch under `gate.scratchRoot`: the `lane-<N>`, `v<N>`, `verify-<N>`, `verifier-<N>` and `kit-<N>` dirs of lane `lane-<N>`, saved the same way at settle and retried by the timer. A folder under `gate.scratchRoot` with any other name is not the daemon's: the reclaim tools judge it. An empty or relative `gate.scratchRoot` does nothing.

A retired lane dir is renamed to `.retiring-<lane id>-<nanoseconds>` and deleted on a thread of its own; a failed delete is logged and retried on the next 60 s tick or daemon start. On Linux and macOS, when that delete is refused for permission (`EACCES` or `EPERM`), the daemon walks the retiring dir, starting with that dir itself, and gives the owner read, write and execute on each real directory it meets inside it that lacks them; it never changes a file's mode, never goes through a symbolic link and never changes the parent of the retiring dir. On macOS the walk also clears only the user-immutable flag `uchg`, on such a directory before changing its mode, and, when a removal is refused with `EPERM`, on the refused entry and on its parent folder inside the retiring dir before trying that removal once more; it acts on a symbolic link itself and never its target, and never touches `schg` or anything outside the retiring dir. A file hard-linked outside the retiring dir shares its flags, so clearing `uchg` clears it on the outside name too, and a failure that remains logs a line naming the path. While a retire is still committing a folder's leftovers, a revive takes the folder back and the folder is kept; once the folder has been renamed, the revive gets a fresh worktree from the branch with the committed leftovers reapplied.

A lane whose cwd is a linked worktree cannot write into the main checkout with the file tools; see `docs/tools.md` (Seat write scope).

A lane that commits is told in its `# Lane` section to end every commit message with a `Source:` line and a `References:` line. A fix commit needs no `Fix-ledger:` line. Only the commit that completes a whole issue carries `Finishes: #N` with its proof, `Fix-ledger: <name> | <done_when> | <use_signal> | <cause>`, and the install-time sweep runs only that row. The proof's `<done_when>` is a shell command that runs the installed binary as `"$FRANK_BIN"` and exits 0, and its `<use_signal>` is `SELECT ...` or `file:<path>:<substring>` for a path that exists in the new tree. The wording is in `assets/texts/lane_tree_worktree.md` and `assets/texts/lane_tree_worker.md`. A shared-checkout lane is not told (`assets/texts/lane_tree_checkout.md`) because it does not commit.

## A lane's report

For a settled lane with an accepted `yield`, `frank lane show <lane> --report` prints that hand-in rather than a later closing note. It uses the parent-style yield rendering and appends every payload field that rendering omitted: strings whole and other values as pretty JSON. A report-only hand-in is the same text as `read agent://<Name>`; structured hand-ins keep that rendering as their prefix and add the omitted fields. The payload comes from the lane row's `data`, or from `run_yield_data` bounded to the lane's own run after a restart. `--json` keeps its existing fields, uses the same hand-in text for `report`, and leaves `data` unchanged. A running lane keeps its current report and pending behavior.

When there is no accepted yield, the row's pointed-at reply and the transcript fallback below still apply, but both are limited to the row's own run; a revive's later entries in the shared transcript are not read. If a later non-wake request cleared an accepted yield, the fallback scan starts after that request, so the cleared hand-in cannot reappear as the replacement reply. In text output, a settled lane whose last reply does not open `READY`, `ROUTINE`, `BLOCKED` or `ALREADY-FIXED` starts with `no hand-in: this is the lane's last reply`; accepted stop openers keep their existing first line so land notices still work. The notice is not added to JSON. For the fallback scan, a yield seat reads the lane's newest `yield`: its `report` string, else the `data` envelope and `{status, details}` shape through `frank_types::yield_report` (a verifier's envelope yields `VERDICT <status>` and its details; a malformed envelope still renders as text), else the payload's readable fields through `frank_types::yield_payload_text` (`yield_report` reads a yield's `explanation` as its text, then each finding as `P<priority> <file>:<lines> <title>` with its body, then the remaining fields as JSON; a yield with no `explanation` renders whole as that object's JSON). A non-empty yield outranks a receipt-carrying narration in an older message. An opener line in an older message, and the yield's own message, keep their old precedence. `report_in` then reads the same chain and, last, the assistant text (`delivered_in` and `report_in`, `crates/frank-session/src/session/lane_report.rs`).

A completed lane whose seat was not offered `yield` (an `explorer`) hands its parent's `task` result its final reply whole; earlier narration does not replace it. A final note that says it will resubmit the report (`I'll resubmit` or `I will resubmit`) still falls back to the earlier report, and failed, cancelled and budget-ended lanes are unchanged. `frank lane show <lane> --report` prints that same final reply when the row's line matches it, with the no-hand-in first-line notice when the reply opens no report word. It scans the transcript only when no reply matches the row, and that scan can show an earlier message that opens `READY`, `ROUTINE` or `BLOCKED`.

A cancelled or failed turn's partial reply is kept in the lane's saved session so `report_in` can fall back to it and a revive replays it: the daemon appends the text streamed for a reply that never ended, else the last ended reply's text, as an assistant message unless the newest saved assistant message carrying text already matches it (trimmed). A lane that yielded and then failed or cancelled therefore keeps its earlier text once, not a second copy, while a lane that never yielded keeps its partial text. When the session file cannot be read the text is appended anyway; a worker-process lane, with no chat in the daemon, writes nothing there (`crates/frank-daemon/src/lanes/runtime/accum.rs`, `crates/frank-daemon/src/lanes/runtime/turn.rs`).

A `yield` call whose arguments were cut off in transit, or are not valid JSON, is refused: its result says nothing of the report arrived and asks for the whole report again in one `yield` call. The raw argument text that did arrive is kept in the session transcript, after the mark `RAW_ARGUMENTS_MARK` on the call's `arguments_error` (`crates/frank-ai/src/wire.rs`), and is written to `refused-yield-<call id>.txt` in the lane's folder each time a reply with such a call is saved, overwriting an earlier file of the same name; a chat with no saved session keeps none (`crates/frank-runtime/src/runtime/chat.rs`). The refusal names that file. When no accepted yield or receipt replaces it, the lane report reader falls back to that raw text and adds `(kept at refused-yield-<call id>.txt in this lane's folder)` (`crates/frank-session/src/session/lane_report.rs`).

A code lane, whose brief carries the line `deliverable: code` (`spawn_facts` appends `deliverable: <kind>` to a spawned item's goal: the item's `deliverable` when it names one, else the seat's `role.toml` `deliverable` when it sets one, else `code` for a writer seat or `research` for a read-only seat; the valid values are `code`, `vault`, `verify`, `research`, `pr`, an unknown value is refused, and `deliverable: code` on a read-only seat is refused in the item's slot naming the seat and saying to use `research` or `verify`, or to omit `deliverable`), ends its `yield` on one of four openers: `READY <sha>` (a landing claim), `BLOCKED <reason>`, `ALREADY-FIXED <sha>` naming a commit that is already an ancestor of the trunk (`git merge-base --is-ancestor`), or `ROUTINE <reason>` for a job that needed no commit. For a lane with its own worktree, `ROUTINE` is accepted only when HEAD is either its start commit (`start_head`, the commit its worktree was cut at, so a helper that made no commit of its own may end `ROUTINE` even when that commit is not on the trunk) or already an ancestor of the trunk, and its worktree is clean (`git status --porcelain` empty, untracked files count). A lane with its own commits that are not on the trunk is refused. A shared checkout is told not to commit, and its HEAD and edits are its parent's, so its `ROUTINE` runs neither test. A bare `ROUTINE` with no reason is refused. A `READY` sha refused because the commit is already on the trunk is answered with advice to open with `ROUTINE`, saying what was done and why there is no commit, and not to make an empty commit. For such a lane the openers gate adds `ALREADY-FIXED` to the seat's `task.resultOpeners` words, so a first line that opens none of them is refused; the refusal after the `task.resultRetries` budget ends the child. An `ALREADY-FIXED` whose sha is blank, names no commit, or is not in trunk is refused with a retryable tool error naming the rule and the accepted openers, and the turn continues. A code lane whose seat has no `task.resultOpeners` entry skips the opener gate, and its report still passes the code-shape check. A bare `READY` with no sha is accepted in a `yield` from a run that cannot commit and from a shared-checkout writer, and refused from a worktree writer. In stopped text it is refused for every writer, so the lane is nudged. A non-code lane is not held to these four openers: its `yield` passes the seat's `task.resultOpeners` gate and its schema, and it matches `ALREADY-FIXED` only as written, and only when its configured list names it. The check is in `crates/frank-tools-lanes/src/tools/yield_tool/code_shape.rs`, read from the brief's text (`crates/frank-tools-lanes/src/tools/yield_tool.rs`). A writer spawned from the CLI with `--write` gets the same line, so it is a code lane too.

The shipped `docs-keeper` seat sets `deliverable = "verify"` in its `role.toml`, so it can open with DOCS-OK or DOCS-GAP. `frank lane spawn`, outside the task tool, does not read a seat's `role.toml` default. See [role folder files](configuration.md#role-folder-files).

A settled lane row that posts its report to its parent by hub mail (not a `task` child, whose parent collects its report itself) stores the mail it owes on the row in the same write as the settle. The mark is cleared once the recipient's inbox line is written and synced. At daemon start, after a resume, any mail still owed is sent, unless the recipient's or the root's inbox already holds it, matched by lane id.

The daemon posts that report for the lane, so the hub takes it also when the lane has already finished there: a report shorter than `lanes.shortMailBytes` waits for its second to end, and a woken run that settles or a hold that ends may close the lane first. The lane's own `hub send` and `frank msg` are still refused from then on.

## A lane's report file

When `lanes.reportDir` names a folder, a lane that settles with a non-blank report has that report saved as `<reportDir>/<YYYY-MM-DD>-<label or lane id>/report.md`, where `<YYYY-MM-DD>` is the UTC date. The label is cut to letters, digits, `.`, `_` and `-`; any other character becomes `-`. The file opens with a front matter block of `lane`, `label`, `seat`, `model`, `kind`, `head` or `base` (the lane's head, else its start head), and `time` (UTC, RFC 3339), then the report text byte for byte. It is written at settle by `save_report` in `crates/frank-daemon/src/lanes/report_file.rs`, the one writer of the file.

The kind is the brief's `deliverable:` when it names one, else the playbook's file stem. When `lanes.reportTemplates` maps that kind to a template, the brief carries the template's `##` headings under `# Report`, so the lane fills them in its yield. A heading the report lacks does not refuse or change the yield: the report is saved as it is, and the front matter gets a `missing:` line that lists those headings.

A write failure is printed to stderr with the path and does not fail the settle. A lane that settles again overwrites its own file. When the folder's file names another lane in its `lane:` line, the report goes to `<date>-<slug>-<lane id>` instead. That check reads the file before the write, so two settles of different lanes in the same second can race.
