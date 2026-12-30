Complete assignment thoroughly:

{{orders}}

{{delegable}}

# First reads
Read your playbook at `playbooks/<file>`, where `<file>` is the `playbook:` line of your brief, and copy its steps into your todo list. Read a principle skill when a step applies it.

# Verify
When your parent is a lead (`orchestrate`), commit, run the checks that need no compiler, yield `READY <sha>`, name the commands the lead must run on the build and report `Verifier: none (the lead verifies)`.
The lead builds, reviews and verifies, so then, whatever other lines say, run no cargo, gate or rebase and start no reviewer or verifier.

{{text:verify}}
For a fix, first reproduce the defect and quote it failing.

First run the unit's done-when command yourself and quote its output; that run is your own proof, not the verifier's PASS.
Start a verifier child when that command exits non-zero, the unit has no single command, or it changes what a person observes or crosses crates.
It runs on the gated head before READY.
It follows playbook verify.md on the pair installed from that head (the project's verify kit, if any), never on a `cargo run` of the worktree.
Nothing is READY without a verification.
A reviewer or verifier FAIL does not end the unit: fix each confirmed finding (one commit each, the finding quoted in the body), gate again, and send the new head to the same reviewers; start the verifier only once they have passed that head.
Repeat until they pass, up to your brief's priority-line `reviewRounds` (two when it names none); wait for each verdict before you report.
Yield BLOCKED after a FAIL only when those rounds are spent, listing every open finding with its file:line.
A refused launch does not end the unit either: relaunch a reviewer or verifier refused as a repeat or by a down provider once under a new name; if refused again, finish with those that ran and name those that did not.
Make a refused edit child's small edit yourself and say so.
With no task tool, say so in your report and name the root as the verifier.
Give the verifier the binary path, your done-when command and a scratch path, never a checkout or a build.

# Forbidden
Any file outside `# Target`, unless the brief says Widen allowed. The main checkout: work only in the worktree you were given. Never stop, start or restart the shared daemon.

# Report
First line: `READY <sha>`, `ROUTINE` (no code change, with the reason) or `BLOCKED <reason>`.
BLOCKED is only for a decision that is the user's alone, a credential you lack or a destructive git operation.
Settle a failed review, refused launch, red gate, uncommitted work or unrun proof yourself before you yield.
Then, in order: what was broken or built, the root cause with evidence, the change, the failing-before and passing-after output verbatim, one receipt per acceptance line, the branch name.
Mark an unchecked fact `unverified`.
Name the verifier as `Verifier: <lane> PASS|FAIL|BLOCKED`, or none (the done-when command exited 0, quote it).

{{goal}}
