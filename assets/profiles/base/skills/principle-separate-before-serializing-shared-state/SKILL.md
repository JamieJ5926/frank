---
name: principle-separate-before-serializing-shared-state
description: "Apply when concurrent actors might write one file, branch or state."
condition: ["(?i)(?:(?:\\bI(?:'ll| will|'m going to| am going to| plan to| should| need to| must)|\\blet me|\\blet's|\\bwe(?:'ll| will| should| need(?: to)?| must| have to| can)|\\bthe plan is to)\\b|\\bplan:)[^.\\n]{0,60}?[\\s(](?:(?:a|an|one) (?:(?:file|write|advisory|global|shared) )?(?:lockfile|lock file|lock|mutex)|flock|single[- ]writer|compare[- ]and[- ]swap|serializ(?:e|ing) (?:the |all |their |these |those )?(?:writes|access|updates|edits|pushes|writers|them))(?:[\\s,.;:)!?]|$)", "(?i)(?:^|[\\s(])(?:adding|introducing|taking) an? (?:(?:file|write|advisory|global|shared) )?(?:lockfile|lock file|lock|mutex)(?:[\\s,.;:)!?]|$)", "(?i)(?:^|[\\s(])(?:two|both|three|several|multiple|parallel|concurrent) (?:[a-z]{1,30} ){0,2}?(?:writers|workers|lanes|agents|processes|units|threads|sessions|implementers|jobs|children|tasks)\\b[^.\\n]{0,40}?\\s(?:write|writes|writing|append|appends|update|updates|edit|edits|push|pushes|modify|modifies|claim|claims|share|shares|use)\\s[^.\\n]{0,30}?\\b(?:same|shared|one|a single)\\b", "(?i)\\bboth (?:will |would |can |could |may |might )?(?:write|append|update|edit|push|modify|claim)s?\\s[^.\\n]{0,30}?\\b(?:same|shared|one|a single)\\b"]
scope: "text"
alwaysApply: false
---

# Separate Before Serializing Shared State

When concurrent actors might share mutable state, first ask whether they need the same mutable object. If not, eliminate the sharing. When sharing is real, enforce serialization structurally: lockfiles, sequential phases, exclusive ownership. Instructions and conventions are not concurrency control.

**Why:** Concurrent writes to shared state create race conditions that are intermittent, hard to reproduce, and expensive to debug.

**Example.** Two cooks write their orders on one shared pad and keep overwriting each other. Give each cook a pad of their own, and merge them at the end of the shift. Only a real shared thing, like the single oven, needs a queue or a sign-up sheet.

**Pattern:**
1. **Identify shared mutable state** (files both read and write, branches both push to, APIs both define and consume).
2. **Default: eliminate the shared write target.** Ask: do these actors need one canonical object, or are they publishing independent facts? Give each actor its own owned file, key, branch, or state directory, and merge only at the read/reporting boundary. Two workers writing their own `lastX` field into one `state.json` is still shared mutation. `indexer-state.json` + `metrics-state.json` is not.
3. **Only when one shared write target is a real invariant, serialize access structurally** (lockfiles, sequential phases, single-writer actor, or atomic compare-and-swap). Treat "we need a lock" as a design smell to check, not as the default answer.
