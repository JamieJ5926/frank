---
name: drive-frank
description: Use when another agent harness with a shell (not the Frank chat) must spawn, wait for, read, steer, stop or land Frank lanes, message a lane or session, check status or read the decision inbox, through the `frank lane`, `frank board`, `frank land`, `frank msg`, `frank status` and `frank inbox` commands and their JSON output.
---

# Drive Frank

Every command below talks to the one daemon in `daemon.dir`. Read stdout for data and stderr for errors. Exit codes are the contract: 0 ok, 1 refused, failed or budget, 2 cancelled (or a clap usage error, see step f), 3 unknown lane, 69 no daemon, 124 wait timeout.

The harness must allow `frank` shell calls without a prompt each time, or every step below stops at a permission dialog. For Claude, add this allow rule to its settings:
```
Bash(frank:*)
```

a. Check the daemon:
```
frank lane list --json
```
Exit 69 with `daemon not running` on stderr means no daemon answers. Stop there and ask the root agent to start it. Do not run `frank daemon start` on the user's live daemon unless they ask.

b. Spawn a lane. Write lanes need `--write`:
```
ID=$(frank lane spawn --task "TASK TEXT" --role SEAT --write)
```
The id prints alone on stdout (`lane-N`), and spawn returns at once. For the whole row, use `--json`, and read `lane`, `state`, `branch` and `head` from it:
```
ROW=$(frank lane spawn --task "TASK TEXT" --role SEAT --write --json)
```
A write lane in a git repo gets its own worktree and branch `frank/lane/<id>`. `--shared` keeps a write lane in the spawn directory with no worktree, for a report that goes under a gitignored directory. `--machine NAME` starts the lane on a `[machines]` peer from the committed HEAD, and a dirty tree is refused (`dirty_tree`). Without `--write` the lane is read-only.

c. Wait. Each bash call returns at about 50 s (it takes one last snapshot after the deadline), so no single call holds a long wait. Always pass `--timeout`, and run this one call:
```
frank lane wait "$ID" --timeout 50 --json >"${TMPDIR:-/tmp}/$ID-wait.json" 2>"${TMPDIR:-/tmp}/$ID-wait.err"; echo "exit=$?"
```
Exit 0 completed, 1 failed or budget, 2 cancelled, 3 unknown lane, 69 no daemon, 124 still running: make the same call again as a new bash call. Without `--timeout` the wait is unbounded, so do not omit it.

d. Read the result:
```
frank lane show "$ID" --report --json     # {"lane","report"}
frank lane show "$ID" --json               # {"lane","tier","state","workflow","transcript","report","error","data"}
```
`workflow` is the verdict object (`kind` and its fields) or `null`. `transcript` is the session file path. On a completed lane (checked on the installed binary) `error` was `null` and `data` was an object holding a `report` string.

e. Land. A worktree lane's branch is `frank/lane/<id>`. Its owner lands it: commit on your branch, run the project's own check and test commands (its AGENTS.md or CONTRIBUTING.md names them), then report READY <sha> and follow the project's landing rule (its `task.landScript`, when the project sets one), never a force push, and never a direct push of the lane branch by you. A remote lane (`--machine`) has no local branch until you fetch it:
```
frank lane fetch "$ID"                     # fetched lane-N to refs/remotes/<machine>/lane/<id> at SHA
```
Check the report's `READY <sha>` line against the branch head before you hand it on.

f. Steer and stop:
```
frank lane send "$ID" "TEXT" --json        # {"lane":"lane-N","op":"sent"}
frank lane cancel "$ID" --json            # {"lane":"lane-N","op":"cancelled"}
frank lane revive "$ID" "TEXT" --json     # the new LaneRow
frank lane revive --batch "TEXT" --json   # {"total","revived":[...],"refused":[{"lane","reason"}]}
```
A `revive` resumes a settled lane's transcript under the same id's seat and parent. A revive of a running lane is refused: use `send`. Exit 2 from a lane verb means a cancelled lane. Exit 2 from a bad flag is clap's usage error, so when 2 comes from a bad flag, read stderr.

g. The board:
```
frank board --json
```
It prints the `boards` array, one entry per parent session with its tasks.

h. Land a gated head. `frank land <branch>` moves the trunk with a lane's or branch's gated head, the same landing as `frank-factory land <branch>`. Its options are `--trunk <BRANCH>` (default: the repo's trunk) and `--remote <NAME>`. Run `frank land --help` before use. Only land when the user asks for that landing, and pass the lane id or the branch name:
```
frank land "$ID"
frank land frank/lane/"$ID"
```

i. Message a lane or session. `frank msg <AGENT> <TEXT>` sends to a hub agent (a lane id or a task child's label) or to a session (id, id prefix or title). `--json` prints the receipts as one JSON array. `--urgent` steers a running session at once, but only the root takes urgent mail from a lane or task child, so leave it off from another harness. Run `frank msg --help` before use:
```
frank msg "$ID" "TEXT"
frank msg "$ID" "TEXT" --json
```

j. Status. `frank status --json` prints the status sections as one JSON object. Top-level keys on the installed binary include `potsRunning`, `lanesSettled`, `daemonError`, `readyBranches`, `openAsks`, `landings`, `mainSha`, `installedSha` and `behind`:
```
frank status --json
```

k. The decision inbox. `frank inbox list --json` prints the open items as one JSON array; add `--all` to include the answered, defaulted and dismissed ones. The `show`, `answer`, `reopen`, `defer`, `dismiss` and `open` subcommands act on one item, and their arguments are in `frank inbox <command> --help`. The inbox needs a running daemon. Answer an item only when the user gives the answer:
```
frank inbox list --json
```

Safety rules:
- Never touch the live daemon's agent dir unless the user asks.
- For an experiment, set `FRANK_CODING_AGENT_DIR` and `HOME` to a scratch dir on the same command line, for example `FRANK_CODING_AGENT_DIR=$S HOME=$S frank lane list --json`.
- Never stop, start or signal the daemon, and never touch its socket, unless the user asks.
- A lane's `--json` row is the source of truth. Do not parse the table output.
