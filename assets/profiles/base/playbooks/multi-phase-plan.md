{{#if factory}}
### Multi-phase or multi-PR plan
{{/if}}
{{#if plain}}
### Multi-phase plan
{{/if}}

{{#if factory}}
`origin/<trunk>` is this repo's trunk; find it with `git symbolic-ref refs/remotes/origin/HEAD` (or the `update.branch`/`land.targetRef` setting): `origin/main` or `origin/master`.
{{/if}}
{{#if plain}}
The trunk is this repo's main branch; find it with `git symbolic-ref refs/remotes/origin/HEAD` (or the `update.branch` setting): `main` or `master`.
{{/if}}

## Workers (a brief may override with a `Workers:` line; the brief wins)
{{#if factory}}
Default: planner REQUIRED; the reviewers the brief's `reviewers:` line names (one reviewer on the seat default when the brief has no such line) on the finished plan, always. If a `task` call to `planner` is refused as switched off, start one by name with `frank lane spawn --role planner`, or switch it on first with `frank role on planner`.
{{/if}}
{{#if plain}}
Default: planner REQUIRED, then one reviewer checks the finished plan, always. If a `task` call to `planner` is refused as switched off, switch it on first with `frank role on planner`, then start it again.
{{/if}}

**You own the plan, not the code. The plan is a checklist an owner runs box by box and the operator audits from the evidence.** Do not implement.

1. When the change is one or two files with an obvious approach, skip the plan. Say so and stop.
2. Settle open questions by prototype before you write. Run `playbooks/prototype.md` for each. Keep the branch, the SHA, and the screenshots for Appendix A. Ask the operator only about a product or preference call that no run can settle. Give options (the **never-block-on-the-human** principle skill).
3. Explore in children with the `task` tool and `agent: frank` and an explicit model, reasoning level and fast or standard speed for the job, per the Subagents section (the **guard-the-context-window** principle skill). If a `task` call to `frank` is refused as switched off, use `explorer` for a read-only helper or do the step yourself. Each returns file pointers, conventions, test commands, and entry points. No inlined dumps.
{{#if factory}}
4. Copy the skeleton below into the plan file and fill every placeholder. Unless the operator names a path, write the file under the agent store's `docs/`. Keep every heading and every sub-block in the order shown. One section per PR. One PR is one change with its own evidence (the **sequence-verifiable-units** principle skill). Name the execution playbook in **How to read this**. A standing program takes `playbooks/orchestrate.md`.
{{/if}}
{{#if plain}}
4. Copy the skeleton below into the plan file and fill every placeholder. Unless the operator names a path, write the file under the project's `docs/` folder. Keep every heading and every sub-block in the order shown. One section per step. One step is one change with its own evidence (the **sequence-verifiable-units** principle skill). Name the execution playbook in **How to read this**. A standing program takes `playbooks/orchestrate.md`.
{{/if}}
5. Write under `/skill:technical-writing` in full, then `/skill:unslop`. The body is one Diátaxis mode, how-to. Appendices hold explanation and reference. Each heading states the task or the finding. No long dashes. No mid-sentence colons.
6. Check the plan against this skeleton and fix every gap (the **encode-lessons-in-structure** principle skill).
7. Hand back. Post the plan path, then stop. Execution starts on the operator's explicit go, under the execution playbook the plan names.

{{#if factory}}
**Verification.** Tests alone are not sufficient verification. A PR is verified only when its unit, live, and perf boxes are all checked (the **prove-it-works** principle skill). That sentence is the verification rule. Every verification block opens with it. The live block is mandatory. Each live check is one box with a concrete scenario, the capture it saves, and its pass predicate. One check is the **Regression check against trunk**, as the skeleton words it; never invent a trunk result. If trunk lacks the feature, the perf gate also isolates the work the diff adds and sets an absolute budget for it plus the end-to-end state the user waits for, never a ratio between unlike scenarios. A PR that changes an interaction is review-gated. It lands like any other unit; the operator reviews it in chat with screenshots and a video after the merge, and nothing waits for it. A PR that changes no interaction writes `**Review gate.** None. <PR id> is not review-gated.` and no boxes under it.
{{/if}}
{{#if plain}}
**Verification.** Tests alone are not sufficient verification. A step is verified only when its unit, live, and perf boxes are all checked (the **prove-it-works** principle skill). That sentence is the verification rule. Every verification block opens with it. The live block is mandatory. Each live check is one box with a concrete scenario, the capture it saves, and its pass predicate. One check is the **Regression check against trunk**, as the skeleton words it; never invent a trunk result. If trunk lacks the feature, the perf check also isolates the work the change adds and sets an absolute budget for it plus the end-to-end state the user waits for, never a ratio between unlike scenarios. A step that changes an interaction is reviewed by the operator afterwards: it is checked like any other step, and the operator looks at it in chat with screenshots and a video; nothing waits for that review.
{{/if}}

{{#if factory}}
**Control skill.** Pick it by surface. Browser, Electron, web, CLI and TUI surfaces use the driver the repo documents for that surface, since Frank ships no control skill for them. Native mobile uses whatever simulator-driving skill the repo has. A PR that touches two surfaces gets live checks on both. A surface with no control skill is a risk in Appendix C, and its live block still names how each check drives it.
{{/if}}
{{#if plain}}
**Control skill.** Pick it by surface. Browser, Electron, web, CLI and TUI surfaces use the driver the repo documents for that surface, since Frank ships no control skill for them. Native mobile uses whatever simulator-driving skill the repo has. A step that touches two surfaces gets live checks on both. A surface with no control skill is a risk in Appendix C, and its live block still names how each check drives it.
{{/if}}

````markdown
# <Program> plan

{{#if factory}}
<Under ten lines. What changes, for whom, the rule the program enforces, and the PR ids in order.>
{{/if}}
{{#if plain}}
<Under ten lines. What changes, for whom, the rule the program enforces, and the step ids in order.>
{{/if}}

## How to read this

One box is one unit of work. Every box names the evidence that checks it. A nested box is a sub-step of the box above it. Check a box only when its evidence exists, a file, a log line, a screenshot, a test run, or a SHA. The body is a how-to. The appendices explain and record.

{{#if factory}}
The program runs `playbooks/<execution playbook>.md`. <Who merges, and which PR ids are the operator's items that stop at merge-ready.>
{{/if}}
{{#if plain}}
The program runs `playbooks/<execution playbook>.md`. <Who checks each step, and which step ids are the operator's items that stop for a decision.>
{{/if}}

Pace: <mega-fast | fast | normal>. <Width and what it means for this program.>

{{#if factory}}
Tests alone are not sufficient verification. A PR is verified only when its unit, live, and perf boxes are all checked.
{{/if}}
{{#if plain}}
Tests alone are not sufficient verification. A step is verified only when its unit, live, and perf boxes are all checked.
{{/if}}

## Program checklist

### Arm the program

- [ ] State the protocol and this plan to the operator, then stop. Start execution only on the operator's explicit go.
{{#if factory}}
- [ ] Read these from trunk at program start. Re-read them at every tick.
  - [ ] `git show origin/main:assets/profiles/base/playbooks/<execution playbook>.md`
  - [ ] `git show origin/main:<control skill path>`
  - [ ] `git show origin/main:assets/profiles/base/skills/<each other leaf skill the program uses>/SKILL.md`
{{/if}}
{{#if plain}}
- [ ] Read these at program start. Re-read them at every tick.
  - [ ] `playbooks/<execution playbook>.md`
  - [ ] `<control skill path>`
  - [ ] `assets/profiles/base/skills/<each other leaf skill the program uses>/SKILL.md`
{{/if}}
- [ ] On the operator's go, arm the audit tick as a one-hour host wake with the tick prompt below. Never leave the cadence to memory.
{{#if factory}}
- [ ] Use this tick prompt, verbatim. "Re-read the execution playbook from trunk. Audit the operation against it and fix drift in this tick. Probe every active lane and judge progress by side effects only. Stand down a stuck lane and dispatch its replacement now. Then post a short status message to the operator in chat only when the audit found a tracked change that no earlier status message reported, such as a PR opened, a code-ready head, a round launched or closed, a verdict, a merge, a stuck agent and the action taken, a blocker added or cleared, or a decision only the operator can make. Name every such change and nothing else. Do not repeat a table, the merged list, or an unchanged blocker. If the audit found none, end the turn with no reply text. Either way, log this tick's row in your decision trail. The row names the items reported, or none."
{{/if}}
{{#if plain}}
- [ ] Use this tick prompt, verbatim. "Re-read the execution playbook. Audit the work against it and fix drift in this tick. Probe every active agent and judge progress by side effects only. Stop a stuck agent and start its replacement now. Then post a short status message to the operator in chat only when the audit found a tracked change that no earlier status message reported, such as a step finished, a head ready for checking, a round launched or closed, a verdict, a merge, a stuck agent and the action taken, a blocker added or cleared, or a decision only the operator can make. Name every such change and nothing else. Do not repeat a table, the merged list, or an unchanged blocker. If the audit found none, end the turn with no reply text. Either way, log this tick's row in your decision trail. The row names the items reported, or none."
{{/if}}
- [ ] On the operator's hold or stand-down, send every owner a zero-writes order at once.

### Spawn owners

{{#if factory}}
- [ ] Spawn one owner per PR with the full lifecycle the execution playbook names.
- [ ] Follow this dependency graph. Start dependent work only after its parent merges, or base it on the parent branch when the execution playbook stacks.
  - [ ] <PR id> and <PR id> are independent and first. Both branch from `main`.
  - [ ] <PR id> after <PR id>.
- [ ] Hold the file boundaries. <PR id or class> touches only `<glob>`.
- [ ] Hold the review gate. <PR ids> change an interaction. They land like any other unit; the operator looks afterwards and says what to change.
{{/if}}
{{#if plain}}
- [ ] Spawn one owner per step with the full lifecycle the execution playbook names.
- [ ] Follow this dependency graph. Start dependent work only after its parent step is checked, or base it on the parent's changes when the execution playbook stacks.
  - [ ] <step id> and <step id> are independent and first. Both start from the project's main branch.
  - [ ] <step id> after <step id>.
- [ ] Hold the file boundaries. <step id or class> touches only `<glob>`.
- [ ] Hold the operator review. <step ids> change an interaction. They are checked like any other step; the operator looks afterwards and says what to change.
{{/if}}

{{#if factory}}
### PR mechanics, for every PR

- [ ] Resolve the forge once. Default to `gh`; if `command -v origin` succeeds and Origin can resolve the repository, use `origin pr` for every PR operation. Record any fallback to `gh`. Never require `gt`.
- [ ] Land the unit: commit on its branch, run the repository's gate (CONTRIBUTING.md, 'How a change lands'), report `READY <sha>`; the lander merges it. No PR. A unit stacked on another lands after its parent.
- [ ] Run the repo's lint and typecheck once before the PR-facing push. Push with hooks on.
- [ ] Run `/skill:no-comments` before review.
- [ ] Triage every review comment, the security reviewer's included, as fix, dismiss or ask.
- [ ] Merge current `origin/<trunk>` into the branch before the gate (never rebase). Keep that merge base in fix rounds.
{{/if}}
{{#if plain}}
### Unit mechanics, for every step

- [ ] Commit on the step's branch, run its check, and hand back the branch or the changed files. Checked by running the program.
- [ ] Run the repo's lint and typecheck once before you hand it back.
- [ ] Run `/skill:no-comments` before review.
- [ ] Triage every review comment, the security reviewer's included, as fix, dismiss or ask.
- [ ] Merge the project's current main branch into the step's branch before the check (never rebase). Keep that merge base in fix rounds.
{{/if}}

{{#if factory}}
### Verdict and merge, for every PR

- [ ] The live checks run once, at the code-ready head. They run again only for new behavior, a redesign, or a large new diff. A rebase, a merge-conflict resolution, or a minor fix runs its done-when command at the new head first; a single verifier follows only when that command exits non-zero. The unit runs the live checks from the PR's **Verify, live** block itself, with their captures, and one reviewer reviews the exact head. The perf lane from its **Verify, perf** block. Two or more audit lanes, each with its own focus, that read the diff and the receipts and distrust the PR body. The root audits the receipts in the merge-ready report before the verdict.
- [ ] Clean only when every lane is `PASS`. Findings go back to the owner, including a defect that a lane filed as a note. A new head gets a fresh verdict.
- [ ] <The merge or append rule from the execution playbook.>
{{/if}}
{{#if plain}}
### Verdict and merge, for every step

- [ ] The live checks run once, at the head the unit hands back. They run again only for new behavior, a redesign, or a large new diff. A rebase, a merge-conflict resolution, or a minor fix runs its done-when command at the new head first; a single verifier follows only when that command exits non-zero. The unit runs the live checks from the step's **Verify, live** block itself, with their captures, and one reviewer reviews the exact head. The perf check from its **Verify, perf** block. Two or more audit checks, each with its own focus, that read the diff and the evidence and distrust the step's summary. The root audits the evidence in the merge-ready report before the verdict.
- [ ] Clean only when every check is `PASS`. Findings go back to the owner, including a defect that a check filed as a note. A new head gets a fresh verdict.
- [ ] <The merge or append rule from the execution playbook.>
{{/if}}

### Boot recipe, for every live check

{{#if factory}}
The unit runs each live check itself, in its own worktree at the PR head. Drive through the driver the repo documents for the surface.
{{/if}}
{{#if plain}}
The unit runs each live check itself, in its own worktree at the step head. Drive through the driver the repo documents for the surface.
{{/if}}

{{#if factory}}
- [ ] `git fetch origin <head-branch> && git checkout <head SHA>`.
{{/if}}
{{#if plain}}
- [ ] `git checkout <head SHA>` of the step's branch.
{{/if}}
- [ ] <Start the backend and the surface. Wait for ready.>
- [ ] <Deliver input only through the control skill's commands. Name the read-only diagnostics.>
{{#if factory}}
- [ ] Save every capture to `$TMPDIR/live-<pr-id>/check-<n>/<slug>.png` and return the paths with the report.
{{/if}}
{{#if plain}}
- [ ] Save every capture to `$TMPDIR/live-<step-id>/check-<n>/<slug>.png` and return the paths with the report.
{{/if}}

## Waves

{{#if factory}}
The lead runs the program one wave at a time. It lands each wave on trunk through the merge rule the execution playbook names, and starts the next wave only after that landing. Units in one wave never share a file. The plan states a build wave's width as `task.width`, never as a number.
{{/if}}
{{#if plain}}
The lead runs the program one wave at a time. Each wave is checked on the main branch through the merge rule the execution playbook names, and the lead starts the next wave only after that check. Units in one wave never share a file. The plan states a build wave's width as `task.width`, never as a number.
{{/if}}

The wave width follows the plan's Pace line: `mega-fast` plans up to 20 units in one wave and start the next unit the moment a slot frees; `fast` uses `task.width`; `normal` keeps the default. A plan for a feature never waits for a bug-fix track to finish before its own units start.

### Wave 0. Research and prototypes

{{#if factory}}
- [ ] Read the code each PR touches. Record the file pointers, conventions and test commands in Appendix D.
{{/if}}
{{#if plain}}
- [ ] Read the code each step touches. Record the file pointers, conventions and test commands in Appendix D.
{{/if}}
- [ ] Prototype each open question per `playbooks/prototype.md`. Record the branch, the SHA and the artifact in Appendix A.
- [ ] Mark each question that stays unproven in Appendix A.
- [ ] Wave 0 closes when every open question in Appendix A has an answer or is marked unproven. Prototype branches do not merge.

### Build wave <k>. Up to `task.width` units

Repeat this block for each build wave, numbered 1, 2 and so on in the order the lead runs them. A unit is one `## <Task>` section below. A unit in wave <k> depends only on units in earlier waves.

{{#if factory}}
- [ ] Unit <PR id>. Glob `<disjoint glob>`. Merge order <n> in the wave.
- [ ] Unit <PR id>. Glob `<disjoint glob>`. Merge order <n> in the wave.
- [ ] Wave <k> closes when <the check, as a command and the output it must print> passes on the head after the last unit in the merge order lands.
{{/if}}
{{#if plain}}
- [ ] Unit <step id>. Glob `<disjoint glob>`. Order <n> in the wave.
- [ ] Unit <step id>. Glob `<disjoint glob>`. Order <n> in the wave.
- [ ] Wave <k> closes when <the check, as a command and the output it must print> passes on the head after the last unit in the order lands.
{{/if}}

### Finish wave. Docs, install and end-to-end acceptance

- [ ] Docs. <Each docs page and README section the feature changes, with the command that checks its links and examples.>
- [ ] Install. <The install of the built artifact, and the command that prints its version.>
- [ ] End-to-end acceptance. <The user-visible scenario, run on the installed artifact, with its capture and its pass predicate.>
- [ ] The finish wave closes when every box above is checked with its evidence.

{{#if factory}}
## <Task as a verb phrase> (<PR id>)
{{/if}}
{{#if plain}}
## <Task as a verb phrase> (<step id>)
{{/if}}

{{#if factory}}
**Depends on.** <PR id, or None.>
{{/if}}
{{#if plain}}
**Depends on.** <step id, or None.>
{{/if}}

**Files.**

- [ ] Edit `<path>`.
- [ ] Create `<path>`.
- [ ] Delete `<path>`.

**Build.**

- [ ] <One change. Name the symbol and the file.>

**You see.**

- [ ] <One observable result, with the exact log line or screen state.>

{{#if factory}}
**Verify, unit.** Tests alone are not sufficient verification. A PR is verified only when its unit, live, and perf boxes are all checked.
{{/if}}
{{#if plain}}
**Verify, unit.** Tests alone are not sufficient verification. A step is verified only when its unit, live, and perf boxes are all checked.
{{/if}}

- [ ] <Test file and the case it gains.> Run `<command>`.

{{#if factory}}
**Verify, live.** Tests alone are not sufficient verification. A PR is verified only when its unit, live, and perf boxes are all checked. The unit runs these checks itself at the PR head, per the boot recipe, on a scratch kit or on the real surface. One reviewer then reviews the exact head.
{{/if}}
{{#if plain}}
**Verify, live.** Tests alone are not sufficient verification. A step is verified only when its unit, live, and perf boxes are all checked. The unit runs these checks itself at the step's head, per the boot recipe, on a scratch kit or on the real surface. One reviewer then reviews the exact head.
{{/if}}

{{#if factory}}
- [ ] Check 1. Regression check against trunk. Run <the same load-bearing scenario> at trunk and head. If trunk lacks the feature, record that and gate <the behavior the diff adds plus the end state the user waits for>. Save `<slug>.png`. Pass when <predicate>.
{{/if}}
{{#if plain}}
- [ ] Check 1. Regression check against trunk. Run <the same load-bearing scenario> at trunk and head. If trunk lacks the feature, record that and confirm <the behavior the diff adds plus the end state the user waits for>. Save `<slug>.png`. Pass when <predicate>.
{{/if}}
- [ ] Check 2. <Scenario.> Save `<slug>.png`. Pass when <predicate>.
{{#if factory}}
- [ ] Check <n>. <Scenario, one box for each live check the PR names.> Save `<slug>.png`. Pass when <predicate>.
{{/if}}
{{#if plain}}
- [ ] Check <n>. <Scenario, one box for each live check the unit names.> Save `<slug>.png`. Pass when <predicate>.
{{/if}}
- [ ] Reviewer. One reviewer reads the diff and the captures at the exact head SHA. Pass when it reports PASS on that SHA.

{{#if factory}}
**Verify, perf.** Tests alone are not sufficient verification. A PR is verified only when its unit, live, and perf boxes are all checked.
{{/if}}
{{#if plain}}
**Verify, perf.** Tests alone are not sufficient verification. A step is verified only when its unit, live, and perf boxes are all checked.
{{/if}}

- [ ] Metric. <What is measured at both trunk and head. If trunk lacks the feature, also name the diff-added work and the end-to-end state the user waits for.>
- [ ] Probe. <The command or procedure, run at trunk and at the head, interleaved. Both sides must produce the metric.>
- [ ] Baseline. Record the trunk <value> first.
- [ ] Rule. <Head against trunk, with the number that fails. If the scenarios differ, add absolute budgets for the diff-added work and the user-visible end state instead of an invalid ratio.>

{{#if factory}}
**Review.** The operator reviews after the merge; nothing waits for it.
{{/if}}
{{#if plain}}
**Review.** The operator reviews after the change lands; nothing waits for it.
{{/if}}

{{#if factory}}
- [ ] Copy check <n> captures into `<media path>/<pr-id>-review-<slug>.png`.
- [ ] Record a 30 to 60 second video of the change on the live surface. Save it as `<media path>/<pr-id>-review.mp4`.
{{/if}}
{{#if plain}}
- [ ] Copy check <n> captures into `<media path>/<step-id>-review-<slug>.png`.
- [ ] Record a 30 to 60 second video of the change on the live surface. Save it as `<media path>/<step-id>-review.mp4`.
{{/if}}
{{#if factory}}
- [ ] Post the screenshots and the video in chat. Report `READY <sha>`; do not wait for a click.
{{/if}}
{{#if plain}}
- [ ] Post the screenshots and the video in chat, and report the branch and its sha; do not wait for a click.
{{/if}}

**Merge.**

- [ ] Root's clean verdict at the exact head SHA.
- [ ] Review comments triaged.
- [ ] Rebased onto current trunk after the verdict, patch-id unchanged.
{{#if factory}}
- [ ] <The owner squash-merges its own PR, or the root appends it to the base-branch stack and the operator lands it bottom-up.>
{{/if}}
{{#if plain}}
- [ ] <How the change reaches the main branch, as the execution playbook names it.>
{{/if}}

## Close the program

- [ ] Every box above is checked with its evidence.
- [ ] Reply to the operator with the report the execution playbook names.

## Appendix A. Prototype evidence

<Each open question a prototype answered, with the branch, the SHA, and the artifact links. Each question that stays unproven.>

## Appendix B. Alternatives rejected

<Each approach weighed and why it lost.>

## Appendix C. Risks

{{#if factory}}
<Each risk with the PR it lands in and what the owner watches.>
{{/if}}
{{#if plain}}
<Each risk with the step it lands in and what the owner watches.>
{{/if}}

## Appendix D. Links and reading list

{{#if factory}}
<Docs to read before editing. Which PRs get `assets/profiles/base/skills/how/SKILL.md` and `assets/profiles/base/skills/interrogate/SKILL.md`. The trail per `assets/profiles/base/skills/show-me-your-work/SKILL.md`.>
{{/if}}
{{#if plain}}
<Docs to read before editing. Which steps get `assets/profiles/base/skills/how/SKILL.md` and `assets/profiles/base/skills/interrogate/SKILL.md`. The trail per `assets/profiles/base/skills/show-me-your-work/SKILL.md`.>
{{/if}}
````

{{#if factory}}
**Reply:** the plan path, the PR ids with their dependencies and the review-gated set, what the prototypes proved and what stays unproven, and the result of the skeleton check in step 6.
{{/if}}
{{#if plain}}
**Reply:** the plan path, the step ids with their dependencies and the operator-reviewed set, what the prototypes proved and what stays unproven, and the result of the skeleton check in step 6.
{{/if}}
