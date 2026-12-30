The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- Remove an In Progress or Blocked item only when the messages show it finished, was cancelled or was replaced, and record which under Done

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]** (user or assistant): [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages.

Say who made each decision, the user or the assistant. Never record the assistant's own choice as the user's, and a [Harness notice] is not the user speaking. When a newer decision replaces an older one, keep the newer and say what it replaced. Quote an unresolved error exactly. Keep any question still waiting for the user's answer in its exact wording under Blocked.

The exact tool calls and the user's own asks are carried for you: they arrive in carried-context tags and are appended to your summary from the session record. Never contradict them, and do not spend the summary restating them.
