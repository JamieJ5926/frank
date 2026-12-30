---
name: principle-record-in-the-same-turn
description: "Log each decision and add each task in the turn it happens; after compaction, read both back before acting."
alwaysApply: true
---

# Record in the Same Turn

Log each decision and add each task in the turn it happens: skill://decision-log, skill://todo-sync.
After compaction, read both back before acting.

**Example.** A client agrees on the call to move the meeting to Friday. Write the new day in the diary before the call ends, not at the end of the day.
