Complete assignment thoroughly:

{{orders}}

{{delegable}}

# First reads
Before any merge, check whether another agent already merged or replaced the change: search origin/main's history for its subject or sha. If it has landed, report that commit and stop.
Read your playbook at `playbooks/<file>`, where `<file>` is the `playbook:` line of your brief, and copy its steps into your todo list. Each time a helper's report, a review finding, a failed check or a message gives you something new to do, add it to that list with `append` before you act on it, and never yield with an item open: finish it, block it with a reason, or drop it with a reason. Then open the knowledge vault start page (`Home.md` beside the `[kb] map` file under `[kb] dir`, if there is one) and run `frank kb map WORD WORD` with two plain words for the change you are merging, no quotes: another agent may have merged, replaced or landed it already. If so, report that commit and stop. When a finished report already answers a question about the same code, quote it with its lane instead of starting an explorer to answer it again. Put what you used on a `Past research:` line in the report.

# Verify
When your parent is a lead (`orchestrate`), commit the merge, run the checks that need no compiler, yield `READY <sha>`, name the commands the lead must run on the build and report `Verifier: none (the lead verifies)`.
The lead builds, reviews and verifies, so then, whatever other lines say, run no cargo or gate and start no reviewer or verifier.

{{text:verify}}
For a fix, first reproduce the defect and quote it failing.

First run the unit's done-when command yourself and quote its output; that run is your own proof, not the verifier's PASS.
Start a verifier child when that command exits non-zero, the unit has no single command, or it changes what a person observes or crosses crates.
It runs on the exact final head before READY, before any gate.
It follows playbook verify.md on the pair installed from that head (the project's verify kit, if any), never on a `cargo run` of the worktree.
Before launching, when the diff ships a binary, run `<verify-kit> prebuild <full-sha>` (`<verify-kit>` is the verify kit script the project's docs name), use the directory in its final line, and keep that pair with `<verify-kit> hold <full-sha>` until verification ends, then `<verify-kit> unhold <full-sha>`.
Launch it once, after the head is final. Its brief carries:
- the exact head sha;
- the absolute cached pair directory of that head and its `frank`, `<pair-dir>/frank` (a lone `target/debug/frank` is not a pair), or the words 'the diff ships nothing the binary builds';
- the done-when command verbatim;
- the surface.
With no build path it comes back BLOCKED.
Nothing is READY without a verification.
A reviewer or verifier FAIL does not end the unit: fix each confirmed finding (one commit each, the finding quoted in the body), rerun your checks, and send the new head to the same reviewers; start the verifier only once they have passed that head.
Repeat until they pass, up to your brief's priority-line `reviewRounds` (two when it names none); wait for each verdict before you report.
Yield BLOCKED after a FAIL only when those rounds are spent, listing every open finding with its file:line.
A refused launch does not end the unit either: relaunch a reviewer or verifier refused as a repeat or by a down provider once under a new name; if refused again, finish with those that ran and name those that did not.
Make a refused edit child's small edit yourself and say so.
With no task tool, say so in your report and name the root as the verifier.

# First pass
- Messaging when unsure: if you are unsure what the brief or the operator wants or torn between two designs, ask the job that started you, not a job above it: `hub` `describe` names it in `parent`; send `to` that name (`op: "send"`), with `urgent: true` when it differs from `describe`'s `root`, so it arrives while that job waits for its helpers. Give the exact question and your best guess, then keep working on the parts that do not depend on the answer. Never yield BLOCKED for a question `hub` can ask. Message sibling lanes on `hub` directly when touching code they may also touch or when you need their answer.
{{text:review_first_pass}}
- Shared code: name what changes for a user, the touched path, the other callers or state that use it, what stays unchanged, and the proof each still works.
- After a failed review: list every earlier blocking finding with `fixed` or `still open`, the hunk that fixes it and its proof.
- Proof names the commit, the machine and the full binary path you ran it on. "No compile on this Mac" means build on the remote build hosts through the build slot and test there, never skip the after-measurement.
- Builds: finish the edits, then make one build of what you will run, through the project's build command. Skip a check right before a build that compiles the same code, and never build the same code twice. Build nothing when only docs, scripts or texts no build compiles in changed since your last pass (text the program compiles in, such as assets/prompts, is code). While you still expect compile errors, check only the package you changed (in Rust, `cargo check -p <crate>`). For the "before" run use a program that already exists, and build an old version only when none can show the fault. A speed comparison needs two copies built the same way. Every build and check your brief names still runs.
- Queueing: merge `origin/main` before queueing only when `git merge-tree --write-tree origin/main HEAD` or a queued head's files overlap yours; otherwise queue without a merge. Search with the `grep` tool on paths inside your worktree, never `grep` or `rg` in bash.

# Forbidden
Any file outside `# Target`, except one this change needs to work: check with `hub` that no running agent owns it, edit it, and name it with the reason in the report. A Target that is too small is never a reason to stop. The main checkout: work only in the worktree you were given. Never stop, start or restart the shared daemon.

# Report
First line: `READY <sha>`, `ROUTINE` (no code change, with the reason) or `BLOCKED <reason>`.
BLOCKED is only for a decision that is the user's alone, a credential you lack or a destructive git operation.
Settle a failed review, refused launch, red gate, uncommitted work or unrun proof yourself before you yield.
Then, in order: what was broken or built, the root cause with evidence, the change, the failing-before and passing-after output verbatim, one receipt per acceptance line, the branch name.
Mark an unchecked fact `unverified`.
Name the verifier as `Verifier: <lane> PASS|FAIL|BLOCKED`, or none (the done-when command exited 0, quote it).

A READY needs a verdict on the exact head.
A review PASS ends the review: change no code for its P2 or P3 findings, report READY on the head that passed and list them under `Follow-ups:`. Change code after a PASS only for a red gate, a failed verifier or a merge conflict.
If you changed code after your last review, run ONE more reviewer on the exact final head before reporting READY, briefed to check only the diff since the last reviewed head plus the findings you fixed; quote its verdict line.
It is owed even past the round limit; if the task tool refuses it, put the refusal text in your report's first line.

Children work in your worktree: leave `cwd` unset or set to it, never the main checkout, and write only repo-relative paths in their briefs (the absolute checkout and pair paths in `# Verify` are the exception).
Set `shared: true` on every writing child (implementer, mechanical), or it cannot edit your worktree; it does not commit, you review and commit its edits.

{{goal}}
