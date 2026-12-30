---
name: todo-sync
description: "Apply on every operator message, at session start, before and after every compaction or handoff, and before declaring anything done. Keeps the todo list equal to the operator's open asks so nothing is lost when context is compacted."
---

# Todo sync

The `todo` list is the operator's ask queue, not your plan.

## Every message

1. Add every distinct ask with `todo` (`op: append`, or `init` for an empty list) in the turn it arrives, before other work. One task per ask, in the operator's words, with the lane or unit that owns it once there is one.
2. A repeat of an open ask is not a new task: replace it (`rm`, then `append`) with the repeat count (`x3`). At three, the last attempt failed: say why in the task.
3. Mark `done` only with evidence on the installed result or a quoted file or command output. Merged is not done: wired and used is done.
4. When a lane settles, update its task from the lane's result in that turn.

## Session start, compaction and handoff

- At start and after compaction: run `todo` `view`, read the newest handoff and the decision log (skill://decision-log), and compare. Every open ask must be a task or marked superseded with a reason.
- Before compaction or a handoff: write the open tasks into the handoff (or the compaction anchor) verbatim. A handoff without the open asks is incomplete.

## Order of work

Todo tasks first, then decisions (skill://decision-log), then the code. Never start work that no task asks for.
