---
name: principle-make-operations-idempotent
description: "Apply to commands, steps or loops that run amid crashes, restarts or retries."
condition: ["(?i)\\b(?:idempot\\w*|(?:retry|rerun|re-run|restart|resume)[- ](?:safe|safety|loop|logic)|(?:safe|safely)(?: to)? (?:retry|rerun|re-run|restart|resume)\\w*|crash[- ](?:safe|safety|recovery)|crash(?:es|ed)?[- ](?:mid|halfway)|partial(?:ly)?[- ](?:prior )?(?:runs?|applied|written)\\w*|stale (?:lock|claim|marker)s?)\\b"]
scope: "text"
alwaysApply: false
---

# Make Operations Idempotent

Design operations so they converge to the correct state regardless of how many times they run or where the previous run stopped. Every state-mutating operation should answer: "What happens if this runs twice? What happens if the previous run crashed halfway?"

**Why:** Commands, lifecycle operations, and processing loops run where crashes, restarts, and retries are normal. If partial state changes the next run's outcome, every restart becomes a debugging session.

**The idea:** derive each step from the state that exists, not from what the previous run meant to do. Read the current state, compare it to the goal, and apply only the difference. A step written this way is safe to repeat, because a repeat finds nothing left to do.

Anything a run leaves behind, such as a lock, a temporary file, a half-written record, or a claimed job, must be recognizable as stale by the next run. Judge staleness by evidence that stays true wherever the previous run could have stopped, not only in the common case. A marker that the next run cannot judge turns every crash into manual cleanup. For example, write to a temporary path and rename it into place, or compare artifacts by content instead of by creation order.

**Example.** Pressing "save" twice should leave one file, not two copies. A recipe that says "add two more eggs" gives a different cake each time it is run twice; "make sure the bowl holds four eggs" gives the same cake however many times you check it. A kettle already on should not start a second boil when someone presses the button again.

**The test:**
1. What happens if this runs twice in a row?
2. What happens if the previous run crashed at every possible point?
3. Does re-execution converge to the same end state?

If any answer is "it depends on what state was left behind," the operation needs a reconciliation step.
