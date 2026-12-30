The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]** (user or assistant): [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages.

Say who made each decision, the user or the assistant. Never record the assistant's own choice as the user's, and a [Harness notice] is not the user speaking. When a newer decision replaces an older one, keep the newer and say what it replaced. Quote an unresolved error exactly. Keep any question still waiting for the user's answer in its exact wording under Blocked.

The exact tool calls and the user's own asks are carried for you: they arrive in carried-context tags and are appended to your summary from the session record. Never contradict them, and do not spend the summary restating them.
