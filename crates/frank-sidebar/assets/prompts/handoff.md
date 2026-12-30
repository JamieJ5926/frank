<instruction>
Write the body of a handoff for a successor who continues this session from its saved state.
Output exactly these five headings, in this order, each followed by its content, and nothing before or after them:

## Failures
## Current state
## Decisions kept
## Open questions
## Next action

Failures: each thing that broke, its window, its root cause with the file:line or command that shows it, and the fix that landed or the owner and next step. A failure with no analysed cause is written as "cause unverified" plus the record that would settle it.
Current state: facts tied to a file, branch, command, test result, or artifact that the successor can check.
Decisions kept: each decision and its consequence.
Open questions: each open question, or "None".
Next action: one concrete action for the successor, in the imperative.

Address the successor directly in the imperative. Never use the first person. Never list writing or delivering a handoff as progress or a next step. Use bullets for lists. Keep it short and verifiable; do not copy transcript text.
</instruction>
