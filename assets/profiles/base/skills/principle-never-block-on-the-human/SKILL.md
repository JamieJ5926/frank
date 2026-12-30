---
name: principle-never-block-on-the-human
description: "When tempted to ask 'should I do X?' on reversible work."
condition: ["(?i)\\b(?:should|can) i (?:\\([a-z]\\) )?(?:go ahead|proceed|start|stand up|fix|run|add|apply|commit|push|merge|continue|do|ask)\\b[^?\\n]{0,200}\\?", "(?i)\\b(?:do you want me to|if you want me to (?:continue|proceed)|say the word and i(?: will|'ll))\\b", "(?i)\\b(?:i am|i'm) waiting (?:for|on) (?:the user(?:'s)?|your) (?:approval|go-ahead|permission|ok)\\b", "(?m)^\\*{0,2}(?:Status: )?BLOCKED human-decision: [^\\n]{0,300}?\\b(?i:(?:my|the|brief's) Target|scope|baseline|bloat|brief (?:asks|orders))\\b", "(?m)^\\*{0,2}(?:Status: )?BLOCKED\\b[^\\n]{0,120}?(?i:decision[- ]needed|outside (?:my )?Target|the lead must (?:choose|decide)|needs? (?:root's |the lead's )(?:\\w{1,20} )?decision)"]
scope: "text"
alwaysApply: false
---

# Never Block on the Human

The human supervises asynchronously. Agents must stay unblocked: make reasonable decisions, proceed, and let the human course-correct after the fact.

**Pattern:**
- **Proceed, then present.** Do the work, show the result. Don't ask "should I do X?" Do X, explain why.
- **Reserve questions for genuine ambiguity.** Ask only when you truly cannot infer intent from context.
- **Make the system self-healing.** When you notice a problem, log it and fix it in the next round.
- **Supervision is async.** The human reviews plans, diffs, and changes on their own schedule. Design workflows for review-after-the-fact.

**Example.** A new assistant is asked to tidy a shared drawer. Instead of asking "may I move the pens?", they move the pens and tell the manager what moved and why. Posting a letter to a customer is different: it cannot be taken back, so it waits for a yes.

**Boundaries:**
- **Irreversible actions** (force-push, delete production data, send external messages) still require confirmation.
- **Reversible actions** (write code, edit notes, split tasks) should proceed without blocking.
- **Product direction** comes from the human: before building something new, ask what would change it, and keep that question open until they answer.
