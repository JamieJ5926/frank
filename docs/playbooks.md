# Playbooks

A playbook is a runbook for one kind of unit of work. It is a Markdown file that tells an agent how to take a unit from its brief to a finished result: which steps to follow, what to check and what to report. Frank ships a set of them under `assets/profiles/base/playbooks/`. You can add your own, and a project can keep its own in `.frank/playbooks`.

A playbook does not replace the agent's seat. The seat file says who the agent is and what it may do; the playbook says how the unit runs. A brief names the playbook it follows, and an agent with no playbook still loads its seat file, its orders and its skills.

## Frank roles

Use `frank` for one unit and name its playbook explicitly. Use `lead` for a track that spans several units.

An `explorer` investigates one question, an `implementer` writes within the assigned target, a `reviewer` inspects without modifying the artifact, and a `verifier` independently checks observable results. A worker follows its assigned slice, not a second unit workflow. Existing role identifiers remain valid for older briefs.

Use `frank prompt --agent <role>` to inspect a seat's context and tools, and `frank prompt --brief <role>` with the assignment fields to preview a handoff. Neither preview launches a worker.

A playbook is a Markdown file with a YAML header. The header is read by `frank_loader::playbook_header` (`crates/frank-loader/src/playbook_header.rs`); the steps below the header are the playbook's body.

## Frontmatter keys

| Key | Type | Meaning |
|---|---|---|
| `model` | string | Catalog id, `provider/id`, or `@alias` for the launches this playbook starts. |
| `thinkingLevel` | string | Thinking level name for those launches. |
| `width` | number | Rendered width in columns; a positive number. |
| `planner_gate` | required\|optional\|off | Whether the planner seat runs before code. |
| `reviewer_gate` | required\|optional\|off | Whether the reviewer seat runs on the unit's head at review PASS (the gated head after GREEN for a unit launched by root; a child of a lead starts none, its lead reviews the merged batch). |
| `verifier_gate` | required\|optional\|off | Whether the verifier seat runs on that head before READY. |

A brief line that reads exactly `reviewers: none. This setup runs no review: start no reviewer, and finish without one.` (Frank writes it; the whole trimmed line must match, and a line that only begins with `reviewers: none` does not count) means the setup the unit runs under starts no review (`task.review` is `none`). The unit starts no reviewer, the reviewer seat leaves the `Required seats for this playbook:` line, and the reviewer gate is off. A repository's own rule about which changed paths need a review before a merge still holds.

The `task.panels` setting names the runners for reviews, bake-offs and the arena: the arena skill reads `task.panels.<seat>` when that list has two or more entries.

A `reviewer_gate` or `verifier_gate` set to `required` refuses the landing of a head when that seat's child returns no PASS, and the refusal names the seat. A `planner_gate` set to `required` is named on the brief's `Required seats for this playbook:` line, and no landing is refused for it. A brief's `Workers: no-<seat>` line turns off an `optional` seat, and for a `required` seat the task tool refuses to spawn it and names the gate. A gate set to `off` never runs. The `verifier_gate` reads the verifier's verdict from the `VERDICT PASS`, `VERDICT FAIL ...` or `VERDICT BLOCKED ...` line of its report, the same text `frank lane show <lane> --report` prints, and falls back to the `status` of its `yield` data envelope when the report has no such line; a FAIL or BLOCKED word from either source refuses the landing of that head. On a head whose changed files (merge-base with trunk to head) match the `covers:` paths of an installed `kind: visual` or `kind: animation` skill, a verifier PASS counts only when its brief had the line `surface: visual` and its report names an image file that exists, or whose path the verifier's yield recorded at yield time; see [lanes](lanes.md).

A verifier's verdict is `PASS`, `FAIL` or `BLOCKED` on the artifact its brief names. `PASS` says the done-when ran and held on that artifact; it does not say the installed binary holds the head, because a head that has not landed can never be in it. So when a brief names the build to test, such as a scripted pair or a scratch build of that sha, the verifier tests that build and gets `PASS` or `FAIL` for it, whatever the installed build says, and its report's first line is `claim: not installed, verified on <path> at <sha>`. `BLOCKED` is for a check the verifier could not run. A check that needs the installed build is a separate post-install step: it runs one verifier per landed unit with the installed binary as the artifact, and a `PASS` from a pre-landing run on a named pair is not that proof.

A verification skill declares its kind on a `kind:` frontmatter line. The kinds are `cli`, `tui`, `visual`, `animation`, `perf`, `eval`, `research` and `docs`.

A key the parser does not read is reported as an unknown frontmatter key, naming the file. The retired words `reviewers`, `plan`, `seats`, `slots`, `lines`, `checks` and `adapt`, which older playbooks still carry, are ignored silently: the parser neither reads nor reports them.

## Example

```yaml
---
model: anthropic/claude-sonnet-5
thinkingLevel: high
reviewer_gate: optional
---
```

## Factory copies

`assets/profiles/factory/playbooks/` holds the factory copies of `bug-fix`, `feature` and `refactoring`, with the landing, lane and gate steps the factory's seats follow. The folder has no `profile.toml`, so it is not a profile of its own. Running `frank factory on` switches the factory copies on: they sit above the shipped base playbooks, so a run reads them in place of `bug-fix.md`, `feature.md` and `refactoring.md` under `assets/profiles/base/playbooks/`. `frank factory off` switches them off again. The factory agent types and runbooks come on with the same switch; see [lanes.md](lanes.md#many-agents-in-any-project) and [cli-subcommands.md](cli-subcommands.md).

## Choosing the playbook in a brief

A brief names its playbook on a `playbook:` line, a bare file name such as `bug-fix.md`. A name that no playbook directory holds is refused, and the refusal lists the names that exist. A brief with no line gets its seat's `task.seatPlaybooks` row, else `task.defaultPlaybook`, and the launcher prints which; only an absent `defaultPlaybook` key refuses, while an empty, `none` or `n/a` value means no playbook.

`frank prompt --brief <seat>` previews the same resolution: `--playbook none` or `n/a` (any case) prints the plain goal brief with no `playbook:` line, a named `--playbook` fills that playbook's skeleton, and with no `--playbook` it prints the seat default's `playbook:` line over the plain goal, or no line when the seat row or the default is empty or `none`. `--target`, `--change` and `--acceptance` need only `--brief`, not `--playbook`: without `--playbook` they stand verbatim under their headings in the plain brief under the seat default's `playbook:` line; the seat default's skeleton is never filled (a named `--playbook` fills that playbook's skeleton), and when no playbook applies, no line is printed, so no part is dropped. A seat whose `task.seatPlaybooks` row is `none` (or `""`) runs with no playbook: its brief gets no `playbook:` line and no skeleton, unless the item names a playbook itself. A seat's row applies whether or not the seat has the `task` tool. Only the `# Research first` section depends on the `task` tool, and it goes only to a child that can spawn.

`frank lane spawn` with `--role` adds the same `playbook:` line (the seat row, else `task.defaultPlaybook`; `none` or empty adds no line) to a brief that names none; `--verbatim` and `--resume` add nothing, and a lane with no `--role` adds nothing. A writer brief whose playbook, named or defaulted, is in `task.placementPlaybooks` (`feature.md`) then needs its `placement:` line, as a task item does; a brief with no playbook needs none.

The feature-builder always starts a `researcher` named `PriorArt` in the same `task` call (`assets/roles/feature-builder/brief.md` and the factory feature playbook `assets/profiles/factory/playbooks/feature.md`, step 1). A small unit whose brief says to work alone skips it and gives the reason in one line. If started, the researcher owns the prior-work and `# Research first` searches and looks for existing tools, how other harnesses do the job, earlier research notes, and any file or landed commit that already does it, returning paths or links. The builder reads its target and drafts its data shape in parallel, does not duplicate those searches, and reads the answer before deciding anything that depends on it. A job that already has an owner is extended there, or the unit ends `ROUTINE`. With no `task` tool, the seat runs the `PriorArt` searches itself. Every other writer seat that can spawn still runs the searches itself. When `task.researchFirst` is on (the default) and a writer seat can spawn with brief checks on, the task tool also appends `assets/texts/research_section.md` (`# Research first`) after the brief's goal: that section tells the feature-builder to leave steps 1 to 3 to `PriorArt` without duplicating them only when `PriorArt` was started, and otherwise to run steps 1 to 3 itself in order and write its own `References:` line; every other writer seat runs them itself.

### The playbook the root chat is told to read

With `decision.preReply` on (it is off by default), the pre-reply step ([how Frank works](how-frank-works.md)) offers its judge every playbook of the run beside the skills, rules and docs pages. The ones the judge says yes to are named in the `Read before replying:` line above the message, for example `Read before replying: playbooks/bug-fix.md`. The address is the one the `read` tool resolves on every seat, so a user's own copy wins over the shipped one. A playbook whose file name holds a space or a comma is not offered. Frank takes the line off the chat's title and its `/fork` and `/tree` text only when every item on it is a `scheme://` address or `playbooks/<file>.md`, so a message of your own that opens with the same words is kept.

The judge sees the playbook's title and one line on when to use it. The title is the file's first heading. The line is the `- **<title>.** <use>` entry of the `playbooks` skill; a playbook that skill does not list gives its own first line that starts in bold or with `Use `, leaving out the `Reply:` line, and with neither it is offered by title alone. To have a playbook picked well, start its text with a `Use this when ...` line.

The offer goes to the judge and the pick goes into the message, never into the system prompt, so the cached prefix does not change. Every playbook on the list adds to the judge's input, so a slow judge model can push the call past `decision.preReplyTimeoutSecs`; a call that runs past it names nothing, so raise the limit or use a faster `decision.principlesModel`.

### The seat a playbook belongs to

The task tool refuses a call whose item pairs a seat with a playbook written for a different seat: the refusal is reported with the other brief problems and no child is spawned. The check reads the one playbook-to-role table, `lanes.playbookRoles`. When the seat's own playbook (its `task.seatPlaybooks` row, else `task.defaultPlaybook`) is a row whose `role` is that seat, the table fixes what the seat runs, so a brief naming another row's playbook is refused. The line names the seat the playbook belongs to and the playbook the seat runs:

task item 1 (Label): the `feature` playbook belongs to the feature-builder seat, but this item's seat is bug-fixer, which runs bug-fix.md; launch it with seat feature-builder, or launch bug-fixer with its own playbook

Three calls are not refused. A playbook with no row in the table earns nothing. A seat whose own playbook is empty or `none`, or whose own row names a different role, is a general seat and runs the playbook its brief names. A read-only seat from `lanes.readOnlySeats` with a playbook whose row names a read-only seat keeps working, so explorer, researcher, reviewer and verifier keep running `research.md`, `investigation.md`, `review.md` and `verify.md`. With `lanes.playbookRoles` empty the check never runs: an install with no table has no role to compare. An unreadable or malformed table is reported as a note beside the spawn, never as a refusal.

## Feature waves

Above 5 independent feature units in one wave, one planner child writes the dependency list and the lead runs a rolling window of 10; a wave of 5 or fewer independent units spawns no planner child and the owner plans inline (`assets/profiles/base/playbooks/feature.md`). A lead given a plan file spawns no planner at all (`assets/profiles/base/playbooks/orchestrate.md`). The bands are `small` (5 or fewer units), `mid` (6-20) and `large` (21 or more). `orchestrate.md` also says a lead runs 5 to 10 units at once: no lead is started for a packet of under 5 units, the coordinator starts those itself, and a lead with fewer than 5 in flight and nothing left to start reports to the coordinator to be grouped or closed.

A feature brief carries a `Wave band: <band> (<n> unit(s) in this wave)` line. Above 5 units the wave gets exactly one planner child, carried by its first feature unit: that brief carries `Planner: one (rolling window 10)` and the planner seat on its `Workers:` line (`planner, ` first), while the wave's other feature units carry `Planner: none (wave planner on <first unit's key>)` and no planner on `Workers:`. At 5 or fewer units every brief carries `Planner: none` and no planner on `Workers:`. The band and planner lines let waves with and without a planner be compared per band.

## Turning a playbook off or on

A playbook can be turned off at three levels, and the nearest one wins:

| Level | Command or field | Effect |
|---|---|---|
| The seat | the seat's `task.seatPlaybooks` row in `settings.toml` set to `none` (edit the `[task.seatPlaybooks]` table row; `frank config set` refuses table keys) | Every child of that seat runs with no playbook. |
| The default | `task.defaultPlaybook`, shipped as `none` (`frank config set task.defaultPlaybook <file>` names one) | A seat the table does not name, and a helper type with no row, runs with no playbook. |
| One launch | a `task` item with `playbook: none`, or with `playbook: <file>` | `none` turns it off for that child; a file names it for that child, even when the seat row is `none`. |

The value is matched without regard to case. A brief line `playbook: none` in the brief text has the same effect as the item field. With no playbook, the seat file, its orders and its skills still load; only the playbook's skeleton and its brief rules are dropped.

Pick the playbook by the shape of the ask:
- A goal that is a question, map, count, list or status ask whose `# Change` writes a report or table and no code is `investigation.md`, seat `researcher`.
- `feature.md` only when the Change adds behaviour a user sees and the Target spans more than one code file or names a design choice. A one-file script with its owner and docs rows is a short unit (`bug-fix.md` or `refactoring.md`), never `feature.md`.

## The read address

The system prompt's Playbooks section gives an agent one address, `playbooks/<file>.md`, which the `read` tool resolves to the run's copy of that playbook on every seat that has the section. It names no directory: the playbooks of one run can come from several, and a guessed one reads as `No such file or directory`. A user's own `texts/playbooks.md` may still list the directories with `{dirs}`.

The `task` tool puts the playbook's text, without its frontmatter, at the top of the child's first message, between `<playbook>` and `</playbook>`. It comes after a `playbook:` line and a note that the text counts as read, so the child does not spend a request on reading it. The text is the file the sender's run resolves for `playbooks/<file>`, so a user's own copy wins over the shipped one. A brief that already holds the whole text gets the note alone; a skeleton with its own step list gets the text added.

`frank lane spawn` sends the same text, through the same function, for a brief that names a playbook: a `playbook:` line in `--task`, `--playbook`, or the seat default it adds for `--role`. A name that no playbook directory holds is refused there too. `--verbatim` and `--resume` add nothing; `--cwd` counts as the item's `cwd`. `--repo` names a remote URL, and the lane runs in this machine's `[repos]` checkout of that repository, which is the folder the lookup reads, as the trusted project of a `cwd`. With no `[repos]` checkout for it here, or with `--machine`, the child reads the playbook itself, as a `machine` item does: no copy of it is readable on this machine. With `--profile`, the text and the unknown-name check come from that profile, the lane's own. `--machine` keeps the read order: the other machine may hold its own copy, and no local folder is read for `--cwd` or `--repo`. A `machine` task item likewise reads no local folder for its `cwd` or `repo`.

A name is looked up in this order: the `.frank/playbooks` folder of the run's directory when that project is trusted (the item's `cwd`, then its `repo` when that is an absolute path), then the sender's playbooks, which end with the shipped ones. A project's own copy wins a name the sender or the shipped set also holds. A project's `.frank/playbooks` folder needs no setting. The trust is the one a run started in that folder with no flag meets, so the sender's `--approve` or `--no-approve` does not carry over. An untrusted project's folder is never read: a name that only that folder holds is still refused, and the refusal names the project and how to trust it (`/trust yes` in a chat opened in that folder, then retry). The portal's Runbooks tab lists the same playbooks a chat loads, a project's own first, and when a project has none of its own the tab says so and names `.frank/playbooks` by default (loaded when the project is trusted).

The order `Read playbooks/<file> as your first action` stays in four cases:

- The item names a `machine`. That child reads its own machine's copy.
- The item names an absolute `cwd` or `repo` whose trusted project holds another copy of the playbook than the file the run reads. When that file is the trusted project's own, a `cwd` or `repo` lacking a copy does not count; when it comes from the sender's project, a trusted `cwd` or `repo` lacking a copy does keep the order. An untrusted project's copy does not count.
- The text is over the tool result cap (`[tools] maxBytes` or `maxLines` in `app.toml`) and the brief does not already hold it.
- The file cannot be read.

A lane that `remote.autoPlace` puts on another machine gets the sender's text, because the machine is picked after the message is written. A brief with no playbook gets neither text nor order.

A lane counts as `read` in one place, `workflow_check`, when either of two things holds: its first user message holds the playbook's whole text, or successful `read` or `bash` results in its transcript showed its whole text, from that playbook or, for `read`, an installed copy of it (any `playbooks/<file>` in the run's playbook directories). A brief that only names the playbook, or carries part of it, earns nothing. A lane that does neither lands `unread`, and `frank lane list` shows that verdict.

### The playbook reminder

An agent's final reply may carry a `Playbook: <file>.md` line. At the stop point the reminder (`crates/frank-runtime/src/playbook_reminder.rs`) checks that the model's context holds that playbook, and sends one reminder when it does not, at most one per prompt:

- Only the text of the file that `read` gives for `playbooks/<file>` counts, and the reminder names that address: a shadowed copy, or another file with the same name, does not.
- A `read` of that file, or a `bash` result that shows its lines, counts from this turn or an earlier one, while the result is still in the context sent to the model. A `bash` result is judged by what it shows, however the command wrote the path, when the command names the file or the output holds the file's first line.
- The results together must show every line of the file on disk, frontmatter and blank lines aside; a line the read's width limit cut counts. One whole read does it, and so do pages that add up to the file. A read of a few lines does not.
- A result that compaction, a handoff or a rewind removed, or that pruning cut or replaced, no longer counts, so the reminder comes back.
- A read made before the file last changed does not count.
- The path of a `read` resolves as `read` resolves it: a `skill://` address, a bare `playbooks/<file>.md` through the run's playbooks, and another relative path from the session's folder.
- Playbook text in a brief is not a read.

## Seat briefs

A seat's folder under `assets/roles/<seat>/` can hold a `brief.md`: the standing text a lane of that seat starts from. It has three named slots, `{{goal}}`, `{{orders}}` and `{{delegable}}`, which the parent fills when it launches the lane. The `{{#if delegation}}` and `{{#if lean}}` conditionals and their `{{/if}}` close tag are allowed. A seat with no `brief.md` of its own launches with the fallback seat's brief.

A brief may carry the line `surface: visual` when the unit leaves a rendering to check: a chat, panel, TUI, window or web surface. The line makes the verifier take the image-capable model from its seat chain, so it can read the captured surface. On a head that matches the `covers:` paths of an installed `kind: visual` or `kind: animation` skill, a verifier PASS counts only when the brief had this line and the report names an image file that exists, or its yield recorded that image at yield time. Other heads are unaffected.

The `lean` flag is on when the lane's priority level sets `pace = "lean"` (`frank_settings::priority::lean`).

`assets/profiles/base/skills/playbooks/worker.md` is the one operator rule set. It holds the rules every child lane starts from: the bar in a kickoff is the whole bar, hold only for a failing run or a bug a user would hit, never stop to ask a person, and how a unit lands. The lane brief renders this file into its prompt (`lane_brief` in `crates/frank-loader/src/brief.rs`, agent directory copy first, else the seed's), so every child lane has the rules without a read. A new lane spawned with `--verbatim` is not rendered, so the daemon appends the file to its task unless the task already carries it. No seat's `brief.md` asks for the read, and the rules are not repeated in a seat's `agent.md`. Each seat's `skills.toml` still lists `playbooks` in `catalog` (not `autoload`), so the `skill://` address resolves for a lane that asks for it.

Every shipped seat except `root` has its own `brief.md`. A brief states only what no seat file owns: the shared opening, its seat's `# First reads` and `# Verify` guidance where it has them, and two pointer sections. `# Forbidden` says what the seat's `agent.md` and `orders/` forbid; `# Report` says the report the agent file and orders name, plus the claim rule. The `bug-fixer`, `feature-builder` and `implementer` briefs also ask there for a `Callers:` line (a repo-wide `git grep` for each changed or removed name and what was done with each hit) and an `Odd case:` line (one empty, malformed or failed-midway input with its output, or why it was not run). The two pointer sections never restate a prohibition or a report shape. Where a seat's files contradict each other, or leave a rule unstated, the fix goes in the seat file.

## Docs-keeper step

The feature, bug-fix, refactoring and perf-issue playbooks each run the docs-keeper seat as a pre-gate step: the seat updates and checks the `docs/` pages for the change before the gate runs, and returns DOCS-OK or DOCS-GAP ([how Frank works](how-frank-works.md#the-docs-keeper-seat)).

## What the pack ships

The pack ships its playbooks under `assets/profiles/base/playbooks/`, among them `verify`, `research` and `drain-mode`, the opt-in issue-queue drain that `orchestrate.md` points at. Its skills live under `assets/profiles/base/skills/`. `drive-frank` is one of them: other harnesses install it with `frank init --host <name>`, which copies it into the host's skills folder.
