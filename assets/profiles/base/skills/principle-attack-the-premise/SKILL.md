---
name: principle-attack-the-premise
description: "Apply when fixes sharing one premise fail the same gate."
condition: ["(?i)\\b(?:second|third|fourth|another|next) (?:fix|attempt)\\b[^.\\n]{0,60}\\b(?:fail(?:ed|s|ing)?|still|didn'?t|did not|broke|broken)\\b", "(?i)\\b(?:previous|last|earlier|prior|both|two) fix(?:es)?\\b[^.\\n]{0,60}\\b(?:fail(?:ed|s|ing)?|didn'?t|did not|still)\\b", "(?i)\\bstill (?:failing|broken|wrong) after\\b"]
scope: "text"
alwaysApply: false
---

# Attack the Premise

When two or more fixes that share one premise have failed the same gate, suspect the premise, not the fixes.

**Why:** Each failed fix is evidence against the belief it assumed. A third fix on the same premise spends effort where the evidence already says the cause is not.

**Pattern:**
- **Write the premise down.** The premise is the one sentence that every failed fix assumed.
- **Test the premise before the next fix.** Find an observation that would come out differently if the premise were false, and make it. Look at how the failures are distributed, not only at how large they are. Make the check rerunnable per [Build the Lever](../principle-build-the-lever/SKILL.md).
- **Follow the evidence.** If it contradicts the premise, the cause is elsewhere. Look for what the failures have in common that the premise did not predict. If it confirms the premise, ask the next "why" per [Fix Root Causes](../principle-fix-root-causes/SKILL.md). The earlier fixes may have treated a consequence instead of the cause.
- **Remove the condition instead of compensating for it**, per the [Laziness Protocol](../principle-laziness-protocol/SKILL.md). If the evidence shows that one part always lands on the losing side, change what puts it there. A mechanism that cleans up after it leaves the cause in place and adds work on every run.

**Example.** A bakery's bread keeps coming out flat. The baker tries a new yeast, then a new oven setting, then a new flour. Each try assumed the same thing: the dough is the problem. When the third try fails, write that assumption down and check it: weigh the dough and time the rise. If the dough is fine, look elsewhere, such as the oven door being opened too early.

**Stop:** Do not start the next fix before the premise is written down and tested.

This principle is distinct from [Redesign from First Principles](../principle-redesign-from-first-principles/SKILL.md), which rebuilds a design around a new requirement. It questions a fact the current design assumes.
