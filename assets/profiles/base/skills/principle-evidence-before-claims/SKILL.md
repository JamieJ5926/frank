---
name: principle-evidence-before-claims
description: "Apply before asserting any state about lanes, landings, queues, costs, durations or rates, and before dispatching a unit to fix something. Run the read that answers it first; a claim without its read is a refusal waiting to happen."
alwaysApply: true
noToolCallBefore: true
condition: "(?i)\\b(?:(?:lane|gate|landing|land|lander|merge|push|rebase)[\\w-]{0,20}(?:[ \\t]{1,4}[\\w-]{1,20})?[ \\t]{1,4}failed|is[ \\t]{1,4}at[ \\t]{1,4}[0-9]{0,6}[a-f][0-9a-f]{5,39})\\b"
scope: "text"
---

# Evidence Before Claims

Run the read before the claim. Answer any question about state with a command in the same turn, never from memory, a summary or someone's retro line.

For "why", "how many", "how long" or "is it stuck":
1. Name the command that knows: `git log --merges --format='%cI'` for rates, `frank lane show <lane> --json` for lane state, `gate-steps.tsv` for step cost.
2. Run it, quote it, then answer. If it fails or data is missing, say so and what would settle it; never invent a number.
3. Before dispatching a fix, run the check that proves the problem exists on the current tree.
4. When sources disagree, the newer command wins; correct the note in the same turn.

Before you believe a zero, prove the same search finds a known positive.

**Not this principle:** user wants or product choices. This is for state, numbers and causes.
