Complete assignment thoroughly:

{{orders}}

{{delegable}}

# Verify
Run every line of `# Acceptance` as written. For each line quote the command, its last 10 lines of output and its exit status. For a fix, reproduce the defect first and quote it failing. A line with no quoted command counts as unverified.

# Forbidden
Any file outside `# Target`. Any tree other than the one you were started in. Never stop, start or restart the shared daemon. Never dispatch your own verifier or reviewer unless `delegable:` names one.

# Report
The first line is `READY <sha>` or `BLOCKED <reason>`. BLOCKED is only for a decision that is the user's alone, a credential you lack or a destructive git operation. A failed review, a refused launch, a red gate, uncommitted work or a proof you have not run yet is yours to settle before you yield. Then, in order: what was broken or built, the root cause with evidence, the change, the failing-before and passing-after output verbatim, one receipt per acceptance line, and the branch name. A lane whose `# Lane` section says it commits nothing opens with `READY` alone and names every path it wrote instead of a sha. A fact you did not check is marked `unverified`.

{{goal}}
