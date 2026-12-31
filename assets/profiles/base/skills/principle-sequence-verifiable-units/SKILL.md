---
name: principle-sequence-verifiable-units
description: "Apply to multi-step work (sweeps, similar-edit runs) and stacked commits and PRs."
condition: ["(?i)\\b(?:I['’]ll|I will|I['’]m going to|I am going to|I plan to|I should|I need to|let me|let['’]s|we['’]ll|we will|we should|we can|we need to|my plan|the plan is|plan:)[^.\\n]{0,80}?[\\s(*](?:multi[- ]?(?:step|phase)|milestones|(?:in|into|across|over|through|as) (?:\\d{1,6}|two|three|four|five|six|several|multiple|separate|small|smaller|verifiable) (?:small |verifiable )?(?:phases|steps|stages|milestones|units|commits|PRs)|(?:phase|milestone) (?:1|one)|stack(?:ed)? (?:the |these |my |small |two |three )?(?:commits|PRs))(?:[\\s,.;:)!?*]|$)", "(?i)\\b(?:this is|this will be|this needs|this calls for) (?:a |an )?(?:[\\w-]{1,20} )?multi[- ]?(?:step|phase)(?:[\\s,.;:)!?*]|$)", "(?i)\\b(?:sweep|migration|rollout|refactor|rename|work|change) (?:runs|will run|proceeds|happens|will happen|lands|will land|goes|will go) in (?:\\d{1,6}|two|three|four|five|six|several|multiple|separate) (?:phases|stages|steps)(?:[\\s,.;:)!?*]|$)", "(?im)(?:^(?:[-*#]{1,3} )?|[.!?] )(?:milestone|phase) (?:1|one)(?: is\\b|:)"]
scope: "text"
alwaysApply: false
---

# Sequence work into verifiable units

Order work as a sequence of small units, each ending in a state you can check, and don't advance until the current one is green. The same discipline runs at two altitudes, how you execute and how you deliver.

**Why:** A break caught at the unit that caused it is cheap to localize. A break caught after a batch is buried, and you have already built further on a broken base. Sequencing those same units into a delivery a reviewer can replay turns "trust me" into "watch it go red, then green."

**Execution.** In a sweep, migration, or any run of similar edits, verify each change before starting the next. Never batch the edits and verify once at the end. Each unit is a before/after bracket: known-good state, one change, run the check, then proceed. Rebase onto clean trunk first so every check measures against the real baseline. When a lever does the edits, the per-unit check is nearly free; run it anyway.

**Delivery.** Stack commits and PRs in the order that proves the work. The canonical shape is the failing run first, then the fix on top. For a bug, the first unit shows the real program failing (red), the next shows the same run passing after the fix (green), so a reviewer sees both the problem and the proof. A test that reproduces the bug is optional evidence where the project keeps tests. Other story orders are a subtraction before the reshape, a baseline capture before the treatment, the scaffold before the feature. Each commit lands on its own and the sequence reads as an argument.

**Example.** A builder redoing a whole kitchen does not wait until the end to test the taps. Check the pipes, then the cabinets, then the tiles, each one passing before the next starts.

**Pattern:**
- Pick the smallest unit that ends in a check: an edit plus its test, or a commit that stands alone.
- Verify before advancing. Red to green per unit, never deferred to a final batch.
- Order the units so the sequence builds confidence on its own, for you while executing and for a reviewer reading the stack.

The sequencing complement to the **prove-it-works** principle skill, which keeps each check real, and the **build-the-lever** principle skill, which makes the per-unit check cheap.
