---
name: principle-exhaust-the-design-space
description: "For a novel UI interaction or architecture decision. Build 2-3 competing prototypes and compare side by side before committing."
condition: ["(?i)\\b(?:no precedent|novel (?:ui|interaction|design)|first time (?:building|designing))\\b"]
scope: "text"
alwaysApply: false
---

# Exhaust the Design Space

When a novel interaction or architectural decision has no established precedent, explore several concrete alternatives before implementation. Building the wrong thing costs more than exploring three options.

**The rule.** When the right answer is not obvious, build 2-3 competing prototypes or sketches. Compare them side by side. Only then commit. Design it twice is this rule by another name. A second flavor of the first shape does not count.

**Example.** A shop wants a new way for customers to pick a size online. Before building one, sketch three layouts: a row of buttons, a drop-down list and a slider. Show all three side by side to a few customers, then build the one they chose.

**When it applies:**
- Novel UI interactions (no prior art in the codebase)
- Architectural choices with multiple viable approaches
- Product design decisions where user experience depends on feel, not logic

**When it doesn't:**
- Mechanical implementation where the pattern is established
- Bug fixes or refactors with a clear target state
- Changes where constraints dictate a single viable approach
