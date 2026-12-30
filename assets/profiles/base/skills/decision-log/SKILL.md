---
name: decision-log
description: "Record durable decisions in the turn they happen, read them back after compaction, and resolve a conflicting instruction from them."
---

# Decision log

- Record each durable decision once, in the same turn it happens, in the project's decision log: decision, why, evidence, result. If the project has none, use the `memory` tool (`op: remember`).
- A replacement is an override: name what it supersedes. Append; never overwrite the log.
- Keep standing preferences with `memory` `remember`.
- After compaction or a handoff, read the decisions back before acting: the project's decision log, then `memory` `recall`.
- Look up the relevant decision before asking again.
- Do not log routine questions, notifications or tool progress.
