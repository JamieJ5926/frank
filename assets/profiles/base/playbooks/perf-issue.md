---
planner_gate: off
reviewer_gate: required
verifier_gate: required
---
{{#if factory}}
### Perf issue

## Your path
- **Child of a lead** (your parent runs `orchestrate`): do steps 1-7, commit on your branch, run only checks that need no compiler, yield `READY <sha>` and name the commands (measurement and verification too) your lead must run on the build. Run no cargo, gate or rebase and start no reviewer or verifier, whatever other lines say: your lead builds the merged batch once, reviews, verifies, gates and queues it with the project's land queue command (its docs name it).
- **Working alone** (every other unit): do steps 1-7, then "Review and verify".

## Workers (explorer is always on, and an implementer named in this seat's list starts even when it is switched off by default: reading goes to explorers, edits to implementers, never done by the unit itself; a brief's `Workers:` line sets only the other seats)
An implementer child runs with `shared: true`, so it edits your checkout and sees your uncommitted work; you commit after it reports. Two implementers in one batch never share a file.

Unless the brief gives the cause as a file and line with its measurement, start ONE `diagnose` child as soon as you have the baseline, before the first edit, and again when a first change moves nothing. Give it the trace, the baseline and what you ruled out, and work from its cause and plan. The `FasterElsewhere` researcher below runs beside it. No planner unless the brief's `Workers:` line names one.

**Measure the original consumer.** Reuse a valid baseline. A negative measurement is not a user decision, a successful fix or a reason to publish an unchanged head. Send the measured result, command, baseline and candidate spread to the lead for a no-gain disposition. Missing inputs, build failures and unrun measurements are not negative results: recover the prerequisite with the owner and finish that step.

{{#if researchOnline}}
**Research switch.** A `Research: on` or `Research: off` line in the brief decides. With no such line it is on, every time. On means: in the same `task` batch as your first explorers, start one `researcher` named `FasterElsewhere` and go on measuring; never wait for it before the baseline is taken. Its brief names the hot path, the language, the libraries with their versions and the machine, and asks: what `frank kb map` and our own reports already say, how other projects made this same thing faster (source, their number, what it cost them), and which known limits or tool traps apply. Two or three ideas with a link each, no essay. Once the trace is there, send it to the researcher with `hub` when the trace points somewhere else. An idea counts only when your own trace shows the cost it removes; name in the report which idea you used, or why none fitted.
{{/if}}

1. Capture a baseline trace via the matching control skill. Vet the baseline, and each later number, with the **benchmark-checklist** skill.
   For matched proof on t0's fixture: the project's compare-pair benchmark script (its docs name it), run as `<bench> t0 --compare-pair --base <base-frank> --head <head-frank> --profile release --runs 10 --aa-pairs 3`, reports host/load, build IDs, elapsed/CPU/memory medians, ranges and n, paired difference, A/A noise and verdict (IMPROVED, WORSE, WITHIN NOISE or NOT COMPARABLE with reason). `--profile release` accepts two release builds or two staged dist builds, never a mix.
   For startup, copy each staged pair directory (the `frank` build with its matching `frank-daemon` beside it, not `frank` alone) into its own `release/` directory (`debug/` plus `--allow-debug` for debug builds); the script rejects SHA-named parent directories. When the project has a startup benchmark script, run it with `--only phases --runs 10 --build base=<base-dir>/release/frank --build head=<head-dir>/release/frank`; for chat replace `--only phases` with `--only works --scripted --works-case new`.
2. `how` to ground hypotheses. Don't claim a perf ceiling without running it first.
   Try the performance mantras in order, cheapest first:
   1. Don't do it. Stop work whose result nothing uses rather than cheapening it.
   2. Do it, but don't do it again.
   3. Do it less.
   4. Do it later.
   5. Do it when they're not looking.
   6. Do it concurrently.
   7. Do it cheaper.

   When an earlier mantra meets the target, stop.
3. Plan the fix from the trace. If it crosses a function boundary, `architect` first. Delegate implementation to a subagent using your configured perf-issue model. Pick each subagent's reasoning level and fast or standard speed for the job, per the Subagents section. Review the diff. Capture a post-fix trace.
   Apply `skill://principle-sequence-verifiable-units`, verifying each attempt before trying the next.
4. Parse and compare the artifacts (JSON to sqlite, diff). "Inconclusive" or wrong-surface is not a pass. Flag it.
5. If this seat has a task tool and `docs-keeper` in its spawns list, spawn one docs-keeper child (seat docs-keeper, `shared: true` so its edits land in your checkout) with the diff and the unit brief, in the same `task` batch as the reviewers; the review doesn't wait for it. Commit its edits on top; the reviewers then read only those lines. READY needs its DOCS-OK; on DOCS-GAP, fix the gap before the gate. An implementer or mechanical seat (no task tool) skips this step and says so in its report.
6. Cite the measurement in the PR.
7. Commit the candidate before yielding it.
   A child of a lead stops here. A unit whose change will ride a gated car (a lead's integration head or the land train's car) skips its own full `frank-factory gate` run and gates once in the car; with `task.carGated` on (read from the merged lane settings), the lane's brief names no gate, the daemon pushes the branch and the land car gates it, even a single head. A unit runs `frank-factory gate` itself only when its brief explicitly says so.

For sustained improvement against a metric rather than a one-off fix, use the Hillclimb playbook (`playbooks/hillclimb.md`).

**Reply:** baseline number, post-fix number, delta, artifact path. Report each research helper's lane, its idea, and whether it was used, measured and dropped, or rejected, with the evidence.

## Review and verify (working alone)
- Run the unit's done-when command (the original acceptance) yourself first on the binary of your head (never the diff) and quote its output; that run is your own proof, not the verifier's PASS. A docs-only unit's done-when is that every command and link in the page runs. Nothing is READY without a verification: a gate's READY identifies a build, not a completed unit.
- Review, always, on your head (the gated head after GREEN when your brief names a gate, else the exact head you yield with no gate): the reviewers the brief's `reviewers:` line names (one `reviewer` on the seat default when the brief has no such line). The reviewer's brief names that head's sha and the whole delta against trunk (`git diff --stat`), lists each risk the diff adds beyond the fix (shared state, caches, a merge with trunk, refusal and lock paths), states no expected verdict, and says no part of the delta is out of scope.
- When a finding or a new request already means a new version, don't wait for the verdict on the old one. Carry on with the change and its build, and have the new version reviewed and checked.
- One `verifier` child runs on that head before READY, once, after the reviewers have passed and the head is final, whether or not the brief's Workers: line names one: it drives the change the way its consumer does and cannot build. Its brief carries the exact head sha, the absolute path of a build of that head (from `<verify-kit> prebuild`, where `<verify-kit>` is the verify kit script the project's docs name, or your own cargo build) or the words 'the diff ships nothing the binary builds', the done-when command verbatim, and the surface. READY waits for its PASS. A seat with no task tool says so in its report and names the root as the verifier.
- The owner stages any required builds and fixtures, not the verifier. Reuse exact builds or overlap `bash <verify-kit> prebuild <full sha>` with independent work. For paired runs use one private LAND_STATE: prebuild baseline, immediately `hold` it, prebuild candidate, immediately `hold` it. Confirm both full SHAs, runnable paths and inputs before handoff. Give the verifier the paths, environment and scratch command requiring no build or live daemon. Keep the exact builds and inputs available until the verifier has exercised the original acceptance, then `unhold` your own pairs on exit.
- Act on review: a FAIL from a reviewer or the verifier is not BLOCKED yet. Give ALL of its blocking findings to ONE implementer child in one brief, and pass no `effort` or `model` on that child: a lane that passes either is refused. Paste each finding whole and unchanged from the reviewer's report: its title, its file and lines, and the reviewer's full explanation with the trigger and every line it cites. Never retell, summarize or shorten a finding, never split the findings across implementers and never make the fix yourself. Put the reviewer's lane id in the brief as well, so the implementer can read the whole report with `frank lane show <lane> --report`. Then retest each fix, gate again only when your brief names a gate, and repeat all required independent reviews and verification on the same revised head until all pass; report BLOCKED only when your review rounds are spent. Only nonblocking minor issues may be deferred.
- Last step: report the exact done-when command, measured results and both independent PASS receipts against the final SHA. If the gate changed the SHA, use its printed SHA for both checks.
{{/if}}
{{#if plain}}
### Perf issue

## Your job
Make one hot path faster with one measured change, and show the number moved. Measure first, change one thing, measure again with the same command.

## Steps
1. Take the hot path and the command that runs it from the brief. Build the program the normal way (the brief or the project's README names the build command).
2. Measure the baseline: run that command 3 times and record each result. Quote the output verbatim, and record the load average with each run. If the machine is busy, measure anyway, interleaved as the benchmark-checklist skill says; never wait for the load to drop.
3. Find the cost: read the code the path runs and look at a timing or profile of it. Write down the one thing that costs most.
4. Make one change aimed at that cost. Try the cheapest fixes first: stop work nothing uses, do work once instead of again, do less, do it later, do it cheaper. Keep the change small and focused on that path.
5. Build again and re-measure with the same command, 3 times. Quote the output verbatim. To compare two builds, measure both the same way on the same workload, and say how much two runs of the same build differ; compare release with release, or debug with debug, never a mix.
6. Check the output is still right: run the brief's correctness command and compare it with the baseline. A faster wrong answer is a fail.
7. Commit the change on your branch, or leave the changed files in place, and report.

## Report
- Baseline: the three numbers, the exact command and the machine.
- After the change: the three numbers, the same command.
- Delta, and whether it is outside the noise between the runs.
- The branch or the changed files, and the correctness check's output.
- Anything you did not measure, marked `unverified`.
{{/if}}
