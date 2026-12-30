---
planner_gate: off
reviewer_gate: optional
verifier_gate: optional
---

### Rebase a stale branch

`origin/<trunk>` is this repo's trunk; find it with `git symbolic-ref refs/remotes/origin/HEAD` (or the `update.branch`/`land.targetRef` setting).

## Your path
- **Child of a lead** (your parent runs `orchestrate`): do steps 1-9, commit the merge on your branch, run only checks that need no compiler, yield `READY <sha>` and name the commands (verification too) your lead must run on the build. Run no cargo, gate or rebase and start no reviewer or verifier, whatever other lines say: your lead builds the merged batch once, reviews, verifies, gates and queues it with the project's land queue command (its docs name it).
- **Working alone** (every other unit): do steps 1-9, then "Review and verify".

## Workers (explorer is always on, and an implementer named in this seat's list starts even when it is switched off by default: reading goes to Haiku explorers, edits to Haiku implementers, never done by the pot itself; a brief's `Workers:` line sets only the other seats)
No planner: the conflict already names the files.

**Landing is not your job.** You make an old branch merge current `origin/<trunk>`, keep both sides' behaviour, and hand back a green head. The root or the lander lands it.

Use this when a head is behind the trunk and `land-branch.sh` (project tool, not shipped here: if absent, stop and report BLOCKED with its name) prints `STALE` with `overlap:` lines, or when a batch merge stops with `CONFLICT`. A head 500+ commits behind is this job, and so is one 50 behind that collides. It is never a landing retry.

1. **Read both sides before you edit.** `git log --oneline <base>..origin/<trunk> -- <file>` for the file the trunk changed, and `git log --oneline <base>..HEAD -- <file>` for the branch. The trunk's commits are the newer behaviour and they are the law; the branch's commits are the intent you are grafting. Name both in your report.
2. **Merge, do not rebase.** Worktree from the branch, `git merge origin/<trunk>`. Rewriting the branch's history loses the pot's gate and its receipts, and a merge keeps the ancestry a landing reads.
3. **Resolve by the rule, file by file.** The trunk's behaviour stays; the branch's intent is added on top. Never revert a trunk commit to make the branch fit, and never keep both versions side by side as a compatibility path.
4. **Three conflict classes, three answers.** Textual conflict: keep the trunk's region and re-apply the branch's edit inside it. Doc or settings table: the trunk's row stays and the branch's duplicate row is deleted, because a duplicate row fails `settings-category`. Semantic overlap: the same feature arrived by two routes, so keep the trunk's version and drop the branch's, naming the trunk commit that covers it.
5. **Never touch the check to make it pass.** The project's settings, receipt, docs-truth and literal checks, its baselines and the gate's other text checks are the contract. A duplicate row, an unassigned key or a counted literal is a defect in the branch.
6. **If the branch is already served by the trunk, say so and stop.** `git cherry origin/<trunk> <head>` lists the branch's commits: a line starting `-` is already in the trunk by patch id. When every commit is present, or when the trunk's commit does the same job by another route, report `drop` with that commit and do not merge.
7. **Hand over the merged head.** A child of a lead stops here. A unit launched by root yields `READY <sha>` on its exact head with no gate: with `task.carGated` on, the lane's brief names no gate, the daemon pushes the branch and the land car gates it. A unit runs `frank-factory gate` itself only when its brief explicitly says so. The repository's gate, run with `env -u GIT_INDEX_FILE` in the worktree (CONTRIBUTING.md, 'How a change lands'), is the gate command for when the brief names a gate. It must print `GREEN`. A `RED` from a test whose files this branch does not touch is a flake: three runs on a clean `origin/<trunk>` worktree through the repository's gate, then name it and gate again. `UNRUN` means cargo never started; rerun.
8. **Report the sha from step 7 and stop. Do not merge trunk again.** The review gate authorises the exact tip of `origin/<branch>`, so a merge made after the review creates a new tip with no PASS and the landing is refused with `PASS=0`. If trunk moved while you worked, say so in the report and let the lander decide; a merge is the lander's move, not yours.
9. **Prove the merge is complete.** `git merge-base --is-ancestor origin/<trunk> HEAD` exits 0, and (for a unit launched by root while `task.carGated` is off) the gate row names the head you report.

**Done when:** step 9 holds, the merge commit or the resolution commits say which side won per file, `--gate` printed `GREEN <branch> <sha>` (only for a unit launched by root while `task.carGated` is off). Report the SHA, the GREEN line when there is one, every conflict with what you kept from each side, and anything you dropped with the commit that made it redundant.

**Not this playbook:** a head that conflicts because the branch itself is wrong (it changes behaviour the trunk relies on) is a fix, not a rebase: route it to Bug fix with the failing test named.

## Review and verify (working alone)
- Run the unit's done-when command yourself first and quote its output; that run is the verification. Nothing is READY without a verification.
- Review, always, on your head at review PASS (for a unit launched by root, the gated head after GREEN while `task.carGated` is off, else the exact head it yields with no gate): the reviewers the brief's `reviewers:` line names (one `reviewer` on the seat default when the brief has no such line).
- A `verifier` child starts when the done-when command exits non-zero, when the unit has no single command or changes what a person observes or crosses crates. It runs on that head before READY, follows playbook verify.md and works on the pair installed from that head (the project's verify kit, when it has one), never on a `cargo run` of the worktree. A seat with no task tool says so in its report and names the root as the verifier.
