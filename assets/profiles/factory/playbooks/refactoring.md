---
planner_gate: optional
reviewer_gate: required
verifier_gate: required
---

### Refactoring

## Your path
- **Child of a lead** (your parent runs `orchestrate`): do steps 1-9, commit on your branch, run only checks that need no compiler, yield `READY <sha>` and name the commands (pin, equivalence and verification too) your lead must run on the build. Run no cargo, gate or rebase and start no reviewer or verifier, whatever other lines say: your lead builds the merged batch once, reviews, verifies, gates and queues it with the project's land queue command (its docs name it).
- **Working alone** (every other unit): do steps 1-9, then "Review and verify".
- **No `task` tool**: skip child steps, do the work yourself, say so once in your report and, working alone, name the root as the verifier.

## Workers (explorer and implementer are always on: reading goes to explorers, edits to implementers, never done by the unit itself; a brief's `Workers:` line sets only the other seats)
Unless the brief lists the moves in order with the callers of each, start ONE `planner` child in your first `task` call, before the first edit, and always start one `researcher` beside it to find earlier attempts at this move and what broke. It writes the move list in order, the callers of each moved name and the behaviour that must not change. With that list in the brief, start no planner. A brief can still name one with a `Workers:` line.

**You own the contract. The structure changes. The behavior does not.**

If the cleanup reveals a missing feature or a real bug, split it out and ship the structural change first against the pinned contract. A redesign is allowed, but name it and route to Feature. Large or cross-cutting structural work belongs to the **figure-it-out** skill.

1. Pin the behavior contract first. Run the **how** skill over the affected subsystem to learn the contract, then write a characterization test, snapshot, or equivalence harness that captures current behavior before any structure moves. If the area has no coverage, write the pin before touching structure. Type check and lint are not a pin.
2. Name the structure the code is missing per **principle-model-the-domain**. Boring code stays when the shape is already clear and local. The reshape must delete branches or invalid states, not add indirection.
3. Name the target shape. State what the module layout, types, and call graph should be if built today (**principle-foundational-thinking**, **principle-redesign-from-first-principles**). If the target crosses a function boundary, run the **architect** skill for parallel design exploration of the shape before the move.
4. Subtract before you add. Delete dead code, collapse one-caller wrappers, drop redundant validators, and remove orphan references before introducing the new shape (**principle-subtract-before-you-add**). The smallest change that reaches the target shape ships (**principle-laziness-protocol**). A speculative cleanup that "might help" gets reverted.
5. Move in small behavior-preserving steps, each keeping the pin green. For API reshapes, migrate every caller and delete the old API in the same wave (**principle-migrate-callers-then-delete-legacy-apis**). No compatibility shims, no parallel old-and-new paths. Spot-check every rename against the actual files. Renames silently miss usages in strings, prose, and back-references. Delegate the mechanical edits to a subagent using your configured refactoring model with a specific scope (file paths, the names being moved, the behavior to hold). Pick each subagent's reasoning level and fast or standard speed for the job, per the Subagents section.
6. Prove behavior is unchanged on the real artifact, not "it compiles" (**principle-prove-it-works**). For larger reshapes, run an equivalence check: a script that diffs old-vs-new outputs, a recorded baseline replayed against the new code, or a smoke run on the matching surface via the relevant control skill.
7. If this seat has a task tool and `docs-keeper` in its spawns list, spawn one docs-keeper child (seat docs-keeper, `shared: true` so its edits land in your checkout) with the diff and the unit brief, in the same `task` batch as the reviewers; the review doesn't wait for it. Commit its edits on top; the reviewers then read only those lines. READY needs its DOCS-OK; on DOCS-GAP, fix the gap before the gate.
8. Confirm the change is worth keeping. The success measure is reduced reader load (**principle-minimize-reader-load**). If the diff does not lower reader load somewhere, revert it.
9. Commit in small ordered steps (never rebase). A subtraction commit, then the reshape, then follow-on cleanup. Shape them with the **sequence-verifiable-units** principle skill, so each slice stays green before the next.
   A child of a lead stops here. When nothing changed, report `ROUTINE` with the reason instead (no commit). Otherwise a unit launched by root yields `READY <sha>` on its exact head with no gate: with `task.carGated` on, the lane's brief names no gate, the daemon pushes the branch and the land car gates it. A unit runs `frank-factory gate` itself only when its brief explicitly says so (docs/gate.md, 'Landing'); the lander merges it (no PR). A unit whose change will ride a gated car (a lead's integration head or the land train's car) skips its own full `frank-factory gate` run and gates once in the car.

## Review and verify (working alone)
- Run the unit's done-when command yourself first on the binary of your head (never the diff) and quote its output; that run is your own proof, not the verifier's PASS. Nothing is READY without a verification.
- Review, always, on your head at review PASS (for a unit launched by root, the gated head after GREEN while `task.carGated` is off, else the exact head it yields with no gate): the reviewers the brief's `reviewers:` line names (one `reviewer` on the seat default when the brief has no such line).
- When a finding or a new request already means a new version, don't wait for the verdict on the old one. Carry on with the change and its build, and have the new version reviewed and checked.
- One `verifier` child runs on that exact final head before READY, after the reviewers have passed and the last commit is made, whether or not the done-when command exits 0. It follows playbook verify.md and works on the pair installed from that head (the project's verify kit, when it has one), never on a `cargo run` of the worktree. The root starts a verifier lane on the landed head; its PASS or FAIL is the verdict.

**Reply:** the structure that changed, the pin you held it against, the equivalence proof, the reader-load delta, what shipped and what got reverted. End your report with the exact done-when command and the READY sha.
