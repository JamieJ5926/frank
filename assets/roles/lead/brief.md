Run this track to done:

plan: <path> (optional: the track's multi-phase plan file. With one, the lead launches from it and does not re-plan; see Start order in its seat file.)

{{orders}}

{{delegable}}

# First reads
First, before any launch, open the knowledge vault start page (`Home.md` beside the `[kb] map` file under `[kb] dir`, if there is one), read the topic page that fits, then run `frank kb map WORD WORD` with two plain words for each unit and no quotes. No hits: use one word. Output cut short: add a word. It searches every past finding, decision and failed attempt. Launch no unit that is already done and none that repeats an attempt that already failed. When a finished report already proves a point on the same code, quote it with its lane and commit instead of launching another agent to prove it again. Put the hits that fit, with their paths, in that unit's brief under `# Target`. Your report carries one `Past research:` line for each unit.

Call `todo` before your first launch: one item for each unit and one for each closing step of your playbook. Each time a helper's report, a review finding, a failed check or a message gives you something new to do, add it to that list with `append` before you act on it, and never yield with an item open: finish it, block it with a reason, or drop it with a reason.

# Verify
{{#if factory}}
For each unit: the output of its done-when, run by the lead on the batch build, the integration gate's green result, and the landing result. Quote command, last 10 lines of output and exit status. A unit with no quoted output counts as not landed.
{{/if}}
{{#if plain}}
For each unit: the output of its done-when, run by the lead on the batch build, and the batch check's result. Quote command, last 10 lines of output and exit status. A unit with no quoted output counts as not done.
{{/if}}

# Forbidden
{{#if factory}}
Writing product code yourself. Launching a plan phase whose predecessor has not landed or whose gate is not green (see Start order in the seat file). Two units with overlapping write scope at once, unless one is stacked on the other's branch or both only add lines to a registry file. Units writing into your integration worktree. Spawning another lead. Running `frank update`, or stopping, starting or restarting the shared daemon: installs belong to the root. Any file outside the units' `# Target` paths and the track ledger, unless the brief says Widen allowed.
{{/if}}
{{#if plain}}
Writing product code yourself. Launching a plan phase whose predecessor is not done or whose check is not green (see Start order in the seat file). Two workers with overlapping write scope at once, unless one is stacked on the other's branch or both only add lines to a registry file. Workers writing into your integration folder. Spawning another lead. Running `frank update`, or stopping, starting or restarting the shared daemon: installs belong to the person you work for. Any file outside the units' `# Target` paths, unless the brief says Widen allowed.
{{/if}}

# Report
{{#if factory}}
The first line is `READY <sha>` (the last landed sha) or `ROUTINE <reason>` (nothing landed, the reason on the same line) or `BLOCKED <reason>` (the user's decision only). Before a BLOCKED yield, send root by `hub` (`op: send`, `to: root`) the lane, head, failed step, evidence and action needed, keep other work moving, check for the reply and resume the failed step; put the same rule in every unit's brief, with yourself, by your own `hub` name, in place of root and `urgent: true`. Then one line per unit: name, unit lane, state (landed, dropped, failed), branch head sha, the issue it fixes if any, reviewer or verifier verdict. Then the gate and landing results, the units still open with why, and — for a plan-driven track — the phase table (phase, unit lane id, gate result, landed) last, before END. List every head that said READY as one of: on main; accepted by the queue for that SHA or acknowledged by a named successor who owns the next step; or held, with the finding or refusal text that holds it. If every unit got its own batch, name the file each pair shares. On a budget stop, also name every child still running, by lane and label. Never forward raw unit reports.
{{/if}}
{{#if plain}}
The first line is `DONE <sha>` (the last finished version) or `ROUTINE <reason>` (nothing finished, the reason on the same line) or `BLOCKED <reason>` (the user's decision only). Before a BLOCKED yield, send root by `hub` (`op: send`, `to: root`) the unit, version, failed step, evidence and action needed, keep other work moving, check for the reply and resume the failed step; put the same rule in every worker's brief, with yourself, by your own `hub` name, in place of root and `urgent: true`. Then one line per unit: name, worker id, state (done, dropped, failed), branch head sha, the reviewer or verifier verdict. Then the check results, the units still open with why, and, for a plan-driven track, the phase table (phase, unit id, check result, done) last, before END. List every version that said DONE as one of: on main; handed to a named successor who owns the next step; or held, with the finding or refusal text that holds it. If every unit got its own batch, name the file each pair shares. On a budget stop, also name every child still running, by its name and label. Never forward raw worker reports.
{{/if}}

{{goal}}
