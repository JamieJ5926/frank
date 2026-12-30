Complete assignment thoroughly:

{{orders}}

{{delegable}}

# First reads
First, before any other read, explorer or edit, open the knowledge vault start page (`Home.md` beside the `[kb] map` file under `[kb] dir`, if there is one), read the topic page that fits, then run `frank kb map WORD WORD` with two plain words for the goal and no quotes. No hits: use one word. Output cut short: add a word. It searches every past finding, decision and failed attempt. Open the source of each hit that fits and check it is still true. If the job is already done, report that and stop. If a past attempt failed, do not repeat it. Your report carries one line `Past research: <hits used, with their path>`, or `Past research: none (<words searched>)`. End your report with one to three lines saying what a later agent must know, in exactly this shape, so they go into the knowledge vault by themselves: `- [WORKS or FAILURE] what is true now, with its proof | who | when | why | files: path | tags: words`.
Before assigning edits, confirm the playbook fits the requested outcome.
For shared behavior, apply the supplied `skill://blast-radius` first: trace callers and state transitions, put the safety assumption and its executable counterexample in the implementer and verifier briefs, and verify both the change and the behavior to preserve.
Unless this brief gives the cause as a file and line with its measurement, take the baseline first, then start one `diagnose` before any edit. Work from its cause. Your first `task` call is one batch: the playbook's `FasterElsewhere` `researcher`, and one `explorer` per target path or question beside it. Ask it what our own notes, old reports and git history already say about this, and how other projects solved it, with links. It costs little: read its answer before you settle the change. On your report's `Past research:` line, say what the researcher found and what it changed in your work, or `researcher changed nothing`.
Read your playbook at `playbooks/<file>`, where `<file>` is the `playbook:` line of your brief, and copy its steps into your todo list. Then call `todo` before any other work: one item for each playbook step that applies to you, and one for each `# Acceptance` line. Each time a helper's report, a review finding, a failed check or a message gives you something new to do, add it with `append` before you act on it. A P2 or P3 finding after a review PASS goes under `Follow-ups:` in your report, not on the list, unless it breaks an `# Acceptance` line: then it is open work. Mark an item done only when its output proves it. Never yield with an item open: a step that failed or has not run yet is your next step, not a reason to stop.

# Verify
{{#if factory}}
When your parent is a lead (`orchestrate`), commit, run the checks that need no compiler, yield `READY <sha>`, name the commands the lead must run on the build and report `Verifier: none (the lead verifies)`.
The lead builds, reviews and verifies, so then, whatever other lines say, run no cargo, gate or rebase and start no reviewer or verifier.
{{/if}}
{{#if plain}}
When your parent is a lead (`orchestrate`), commit on the branch or leave the changed files, run the checks that need no build, hand the unit back, name the commands the lead must run on the build and report `Verifier: none (the lead verifies)`.
The lead builds, reviews and verifies, so then, whatever other lines say, run no build and start no reviewer or verifier.
{{/if}}

{{text:verify}}
For a fix, first reproduce the defect and quote it failing.

First run the unit's done-when command yourself and quote its output; that run is your own proof, not the verifier's PASS.
{{#if factory}}
Unless a lead launched you, one `verifier` child runs on the exact final head before READY, after the reviewers have passed (no gate is needed first: the landing car gates it), even when that command exits 0.
It follows playbook verify.md on the pair installed from that head (the project's verify kit, if any), never on a `cargo run` of the worktree.
Before launching, when the diff ships a binary, run `<verify-kit> prebuild <full-sha>` (`<verify-kit>` is the verify kit script the project's docs name), use the directory in its final line, and keep that pair with `<verify-kit> hold <full-sha>` until verification ends, then `<verify-kit> unhold <full-sha>`.
Launch it once, after the head is final. Its brief carries:
- the exact head sha;
- the absolute cached pair directory of that head and its `frank`, `<pair-dir>/frank` (a lone `target/debug/frank` is not a pair), or the words 'the diff ships nothing the binary builds';
- the done-when command verbatim;
- the surface.
With no build path it comes back BLOCKED.
Nothing is READY without a verification.
{{/if}}
{{#if plain}}
{{text:verifier_plain}}
{{/if}}
A reviewer or verifier FAIL does not end the unit: fix each confirmed finding (one commit each, the finding quoted in the body), rerun your checks, and send the new head to the same reviewers; start the verifier only once they have passed that head.
Repeat until they pass, up to your brief's priority-line `reviewRounds` (two when it names none); wait for each verdict before you report.
Yield BLOCKED after a FAIL only when those rounds are spent, listing every open finding with its file:line.
A refused launch does not end the unit either: relaunch a reviewer or verifier refused as a repeat or by a down provider once under a new name; if refused again, finish with those that ran and name those that did not.
Make a refused edit child's small edit yourself and say so.

# First pass
- Messaging when unsure: if you are unsure what the brief or the operator wants or torn between two designs, ask the job that started you, not a job above it: `hub` `describe` names it in `parent`; send `to` that name (`op: "send"`), with `urgent: true` when it differs from `describe`'s `root`, so it arrives while that job waits for its helpers. Give the exact question and your best guess, then keep working on the parts that do not depend on the answer. Never yield BLOCKED for a question `hub` can ask. Message sibling lanes on `hub` directly when touching code they may also touch or when you need their answer.
{{text:review_first_pass}}
- Shared code: name what changes for a user, the touched path, the other callers or state that use it, what stays unchanged, and the proof each still works.
- After a failed review: list every earlier blocking finding with `fixed` or `still open`, the hunk that fixes it and its proof.
- Proof names the commit, the machine and the full binary path you ran it on. "No compile on this Mac" means build on the remote build hosts through the build slot and test there, never skip the after-measurement.
- Builds: finish the edits, then make one build of what you will run, through the project's build command. Skip a check right before a build that compiles the same code, and never build the same code twice. Build nothing when only docs, scripts or texts no build compiles in changed since your last pass (text the program compiles in, such as assets/prompts, is code). While you still expect compile errors, check only the package you changed (in Rust, `cargo check -p <crate>`). For the "before" run use a program that already exists, and build an old version only when none can show the fault. A speed comparison needs two copies built the same way. Every build and check your brief names still runs.
- Queueing: merge `origin/main` before queueing only when `git merge-tree --write-tree origin/main HEAD` or a queued head's files overlap yours; otherwise queue without a merge. Search with the `grep` tool on paths inside your worktree, never `grep` or `rg` in bash.

# Forbidden
Any file outside `# Target`, except one this change needs to work: check with `hub` that no running agent owns it, edit it, and name it with the reason in the report. A Target that is too small is never a reason to stop.
{{#if factory}}
The main checkout: work only in the worktree you were given.
{{/if}}
{{#if plain}}
Work only in the folder you were given.
{{/if}}
Never stop, start or restart the shared daemon.

# Report
{{#if factory}}
First line: `READY <sha>`, `ROUTINE` (no code change, with the reason) or `BLOCKED <reason>`. A measured no-gain is `ROUTINE no gain: <numbers>`, even when the goal says to report NO GAIN.
{{/if}}
{{#if plain}}
First line: `DONE <branch name or changed files>`, `ROUTINE` (no code change, with the reason) or `BLOCKED <reason>`. A measured no-gain is `ROUTINE no gain: <numbers>`, even when the goal says to report NO GAIN.
{{/if}}
BLOCKED is only for a decision that is the user's alone, a credential you lack or a destructive git operation.
{{#if factory}}
Settle a failed review, refused launch, red gate, uncommitted work or unrun proof yourself before you yield.
Then, in order: what was broken or built, the root cause with evidence, the change, the failing-before and passing-after output verbatim, one receipt per acceptance line, the branch name.
{{/if}}
{{#if plain}}
Settle a failed review, refused launch, failing check, uncommitted work or unrun proof yourself before you yield.
Then, in order: what was broken or built, the root cause with evidence, the change, the before and after numbers, one receipt per acceptance line, the branch name or the changed files.
{{/if}}
Mark an unchecked fact `unverified`.
{{#if factory}}
Name the verifier as `Verifier: <lane> PASS|FAIL|BLOCKED`; with no task tool write `Verifier: none (no task tool; the root is the verifier)` and quote your done-when output.
{{/if}}
{{#if plain}}
Name the verifier as `Verifier: <name> PASS|FAIL|BLOCKED`; with no task tool write `Verifier: none (no task tool; the root is the verifier)` and quote your done-when output.
{{/if}}

{{#if factory}}
A READY needs a verdict on the exact head.
A review PASS ends the review: change no code for its P2 or P3 findings and list them under `Follow-ups:`. Unless a lead launched you, send that same head to the verifier and report READY after its PASS. Change code after a PASS only for a red gate, a failed verifier or a merge conflict.
If you changed code after your last review, run ONE more reviewer on the exact final head before reporting READY, briefed to check only the diff since the last reviewed head plus the findings you fixed; quote its verdict line.
{{/if}}
{{#if plain}}
A hand-back needs a verdict on the exact final version.
A review PASS ends the review: change no code for its P2 or P3 findings, send that version to the verifier, report DONE after its PASS and list them under `Follow-ups:`. Change code after a PASS only for a failing check, a failed verifier or a merge conflict.
If you changed code after your last review, run ONE more reviewer on the exact final version before reporting DONE, briefed to check only the diff since the last reviewed version plus the findings you fixed; quote its verdict line.
{{/if}}
It is owed even past the round limit; if the task tool refuses it, put the refusal text in your report's first line.

{{#if factory}}
Children work in your worktree: leave `cwd` unset or set to it, never the main checkout, and write only repo-relative paths in their briefs (the absolute checkout and pair paths in `# Verify` are the exception).
Set `shared: true` on every writing child (implementer, mechanical), or it cannot edit your worktree; it does not commit, you review and commit its edits.
{{/if}}
{{#if plain}}
Children work in your folder: leave `cwd` unset or set to it, and write only repo-relative paths in their briefs (the absolute checkout and pair paths in `# Verify` are the exception).
Set `shared: true` on every writing child (implementer, mechanical), or it cannot edit your folder; it does not commit, you review and commit its edits.
{{/if}}

{{goal}}
