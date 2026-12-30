### Visual parity

## Workers (explorer is always on, and an implementer named in this seat's list starts even when it is switched off by default: reading goes to Haiku explorers, edits to Haiku implementers, never done by the pot itself; a brief's `Workers:` line sets only the other seats)
Default: no planner (the reference image is the plan); the reviewers the brief's `reviewers:` line names (one reviewer on the seat default when the brief has no such line) on the gated head after GREEN, always. Run the unit's done-when command yourself first and quote its output; that run is the verification. A verifier runs once on the gated head before READY, after the reviewers have passed, whether or not the brief's Workers: line names one: it drives the change the way its consumer does, cannot build, and READY waits for its PASS. A docs-only unit is the one exception; its done-when is that every command and link in the page runs. Nothing is READY without a verification. Not READY yet is not BLOCKED: a FAIL from a reviewer or the verifier means hand its blocking findings to ONE implementer child, each pasted whole and unchanged from the report with the reviewer's lane id (never your own summary of a finding, and never your own edit), gate again and send the new head back for review, and you keep going until it passes or your review rounds are spent. A seat with no task tool says so in its report and names the root as the verifier.

**You own pixel-exact equivalence. The baseline is the spec. You do not touch it.** Equivalence is verified by image diff, not by eye.

1. Establish the baseline first, before any migration: a visual regression harness that screenshots the current component across its states, plus the target when matching two implementations. No baseline, no parity claim.
2. Anti-shortcut clauses, stated and held: no harness modifications, no baseline tampering, no component restructuring to make a diff pass. If the baseline looks wrong, report `BLOCKED` naming the baseline.
3. Migrate one component at a time. Parallelize across worktrees, one owner per component (the **separate-before-serializing-shared-state** principle skill). Shared primitives migrate first as a blocking phase.
4. Verify each component against its baseline via image diff on the matching surface via the control skill. A nonzero diff is a fail. Investigate the pixel delta. Repeat per component until the diff is zero.
5. Land it: commit on your branch, run the repository's gate (CONTRIBUTING.md, 'How a change lands'), then report `READY <sha>`; the lander merges it (no PR) per component or per safe batch.

**Reply:** components migrated, the diff result for each, the baseline harness location, what's left.
