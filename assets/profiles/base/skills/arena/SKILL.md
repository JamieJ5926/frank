---
name: arena
description: >-
  Opt-in parallel candidate generation, cross-judge, base pick and graft. Only when explicitly asked (/skill:arena or 'arena this') or when a brief carries Arena: on. Never the default for routine work.
disable-model-invocation: true
---

# Arena

Opt-in toggle, like the review panel setting: run Arena only when the user explicitly asks for it (`/skill:arena`, `arena this`, `throw it in the arena`) or a brief carries an effective `Arena: on` line, and a later explicit `Arena: off` or user statement turning arena off overrides either opt-in. Without one of those, do not run Arena and do not spawn candidate fan-out for it: do your normal single plan or one careful attempt. Playbooks, leads and planners must never make Arena mandatory or run it on every task. A lane or Frank unit that received `Arena: on` may read this skill at `skill://arena` and run its phases within its own `spawns` allowlist and root-vs-lane model rules below.

Open a todolist with one entry per phase (Frame, Fan out, Cross-judge, Pick, Graft, Verify) before launching anything.

## Phase A: Frame

Every candidate gets the same prompt, so the prompt is the contract.

1. State the artifact each candidate is producing.
2. Derive the rubric, 3-6 concrete gradeable criteria for what success looks like on *this* task. It is the picker's tool in Phase D. Candidates only see the task.
3. Pick the runners. Root chat callers may set `model` and `effort` on `task` items. A lane caller (any `task` child running inside a Frank unit, lead or seat) must NOT pass `model`, `effort`, `preset`, `profile`, `models` or `reviewers` on `task` items and must NOT write model slugs on `reviewers:` or `panel for ...:` lines in briefs it passes down: Frank refuses those from lanes (`lane_model_refusal`). Lane callers pick models by choosing seats whose live `frank role show <seat>` `model` values differ as needed. Never hard-code model slugs from old Cursor tables; use a brief's `Workers:` or runner names when the brief names models and is allowed to. Also read the configured panel runners with `frank config show --key task.panels`: `task.panels.<seat>` names the configured runners for reviews, bake-offs and the arena (`docs/playbooks.md`), so root chat may take candidate or judge model ids from non-empty `task.panels` lists (set as explicit `model` on root's `task` items), while a lane uses only panel ids its own brief already relays unmarked and otherwise leaves `model` blank. Omitting `model` runs inherited tree model grants when present, else the seat's configured default (it does not copy the parent's model); read settled candidate lanes' `.model` via `frank lane show <lane> --json` before claiming candidates ran on different models. If root chat's explicit `model` slug is rejected by `task`, pick another valid configured model id read live from `frank role show` (or a same-family slug in the error's list) and say which model ran; never retry `model` overrides from a lane. Spawn more runners when the arena covers multiple design directions. Use the same model N times when the work is generation-bound rather than judgment-sensitive. Root chat sets `effort` per candidate for the job; a lane leaves `effort` unset.
4. Give each candidate its own output location (a git worktree where possible, otherwise `$TMPDIR/arena-<slug>/candidate-<n>/`), per the **separate-before-serializing-shared-state** principle skill.

## Phase B: Fan out

Spawn all N candidates in ONE `task` call (Frank `task` runs items concurrently and delivers each result when it ends; do not pass Cursor's `run_in_background` flag, which is not a Frank `task` parameter). Give each item its task, the path to shared grounding, its own output path and a writing seat only if the candidate edits files (a read-only design candidate can use `agent: "explorer"` or `agent: "planner"` with its output in its reply), plus instructions to produce the artifact and a short rationale naming the alternatives it considered and what it rejected. A lane caller omits `model` and `effort` here too; for read-only design candidates `agent: "explorer"` or `agent: "planner"` runs without a worktree on the effective model: inherited tree model grants when present, otherwise each seat's configured model (Phase A/C's settled `.model` check applies).

If a candidate produces no output, proceed with N-1 and note the dropout.

## Phase C: Cross-judge

After all Phase B candidates complete, pick one judge from a vendor other than yours (the parent's vendor; Fable counts as Claude for this check). Check vendor by the model's vendor family (`chatgpt/` is OpenAI; Fable counts as Claude; read live values with `frank role show <seat>` rather than assuming seat-to-model names stay fixed).  Root chat caller: spawn the judge with `agent: "explorer"` and `model` set to an explicit model id from another vendor, read from `task.panels` entries (`frank config show --key task.panels`), `frank role show reviewer` or `frank role show feature-builder` (check the id's vendor family), or a brief-named judge model when the brief names one. Lane caller: omit `model` on the `task` item (passing `model` from a lane is refused) and use `agent: "explorer"` when `explorer` is in your own `spawns` allowlist (check your `task` tool description or `roles/<seat>/agent.md`; if your `spawns` does not allow `explorer`, skip or hand off as below). A child with omitted `model` runs on inherited tree model grants or the seat default (`grants.rs` model inheritance, not necessarily `frank role show`), so after spawning read the judge lane's actual `.model` from `frank lane show <lane> --json` and state which model and vendor judged. If the served judge model is on your own vendor (or `explorer` is not spawnable by you), NEVER silently judge on your own vendor: hand the rubric and candidate file paths or inlined texts back to root chat in your reply with the line `ROOT CROSS-JUDGE NEEDED` (root chat can set an explicit other-vendor `model`; pass paths and inline text, never `agent://` links), or record the cross-judge as skipped with its reason when root handoff is unavailable. Never judge on the same vendor as the caller when a valid other-vendor model or seat is available. If root chat's explicit slug is rejected by `task`, try another configured other-vendor model once; if no valid other-vendor model is available, skip the judge and say so in Outputs rather than judging on your own vendor. Use `agent: "explorer"` rather than `reviewer` so headless design candidates never need a review head under `task.briefCheck` or `task.reviewVerdictSteer`. The judge sees the rubric and the candidates by sanitized label: give readable file paths for candidates saved to disk and inline the full reply text for candidates that returned only a reply (never pass the judge `agent://` links from your child registry, which it cannot resolve). Tell it to read every candidate, score each criterion, and recommend a base with rationale, spawning no children. It runs in parallel with your reading in Phase D. Don't spawn it while candidates are still writing.

## Phase D: Pick a base

Read every candidate end to end before picking. Score each against the rubric criterion by criterion, not on holistic feel, and compare with the cross-judge when Phase C ran one. Agreement on the base confirms the pick. Disagreement means one of you is biased or the rubric was ambiguous. Read both rationales before deciding.

Pick the base a future maintainer can extend most easily without breaking invariants. When two feel tied, prefer the cleaner boundary or smaller API, per the Laziness Protocol.

## Phase E: Graft

Walk each losing candidate once more for what is worth porting into the base, usually one or two things per candidate, not most of it. Fold each graft in by hand, per the **redesign-from-first-principles** principle skill, so the result stays coherent under one mental model. Don't paste mechanically.

If the candidates converge on one shape, that is strong agreement. Note it and ship the consensus shape. No graft is needed. If they wildly diverge, Phase A was under-specified. Reframe and re-run rather than averaging the divergence.

## Phase F: Verify

Verify the synthesized artifact like any other output, per the **prove-it-works** principle skill. If verification finds a problem the arena missed, either Phase A was wrong (re-frame and re-run) or a candidate caught it and you missed the graft (go back to Phase E). Don't paper over it.

## Outputs

One synthesized artifact, with a short synthesis note alongside naming the base and why, the cross-judge's verdict or that Phase C skipped the judge, each graft with its source candidate, what was rejected and why, any convergence or dropouts, and the verification result.
