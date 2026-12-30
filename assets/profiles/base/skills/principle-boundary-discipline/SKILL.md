---
name: principle-boundary-discipline
description: "Apply when wiring validation, error handling or adapters."
condition: ["(?i)\\b(?:add|adds|added|adding|implement(?:s|ed|ing)?|introduc(?:e|es|ed|ing)|need(?:s|ed)?)\\s+(?:(?:a|an|the|some|another|more|new|better|proper|explicit|strict|extra|basic|input|config|argument|request|null|nil|bounds?|range|path|size|length|type|schema|early|\\w+-[\\w-]+)\\s+){0,3}(?:validation|validators?|guards?|sanitiz(?:ation|ing|er|e)|error[ -]handling)\\b", "(?i)\\b(?:write|writes|wrote|writing)\\s+(?:(?:(?:a|an|the|some|another|more|new|better|proper|explicit|strict|extra|basic|input|config|argument|request|null|nil|bounds?|range|path|size|length|type|schema|early|\\w+-[\\w-]+)\\s+){1,3}(?:validation|validators?|guards?|sanitiz(?:ation|ing|er|e)|error[ -]handling)|validation|validators?|sanitizers?|error[ -]handling)\\b", "(?i)\\b(?:validat|sanitiz|sanitis)(?:e|es|ing)\\s+(?:(?:the|a|an|each|every|all|incoming|user|raw|external|cli|command[ -]line|webhook|api|config|request)\\s+){0,3}(?:inputs?|config|configuration|settings|arguments?|args|request|payload|flags|params|parameters)\\b", "(?i)\\b(?:must|should|needs? to|has to|will)\\s+be\\s+(?:validated|sanitized|sanitised)\\b"]
scope: "text"
alwaysApply: false
---

# Boundary Discipline

Place validation, type narrowing, and error handling at system boundaries. Trust internal code unconditionally. Business logic lives in pure functions. The shell is thin and mechanical.

**Why:** Scattered validation is noisy, redundant, and gives a false sense of safety. Keep logic out of framework wiring so it can be tested without the framework.

**The pattern:**
- **At boundaries** (CLI args, config files, external APIs, network protocols): validate, return errors, handle defensively.
- **Inside the system:** typed data, error propagation, no re-validation. Trust the types.
- **Across the boundary.** Expose domain concepts, not the boundary's private representation. Keep general-purpose mechanism inside and special-purpose policy at the edge.

**Applications:**

Validation and error handling:
- Validate config at parse time (the boundary), not inside business logic
- Parse raw data into domain types at the boundary
- Do not re-export transport, storage, framework, or wire types through the public surface
- No redundant nil checks deep in call chains if the boundary already validated

Code organization:
- Business logic in pure functions with no framework dependencies
- Parse functions: pure transforms from raw bytes to typed state
- Prompt construction: structured state in, string out
- Scoring and assessment: pure transforms from state to results

**The tests:**
- "Is this data crossing a system boundary right now?" If not, validation is redundant.
- "Can this be a pure function that the shell just calls?" If yes, extract it.
