---
name: principle-redesign-from-first-principles
description: "Apply when integrating a new requirement into an existing design."
condition: ["(?i)\\b(?:new requirements?|fit(?:ting)? (?:this|it) into|integrate into the existing|bolt(?:ed|ing|s)? on)\\b"]
scope: "text"
alwaysApply: false
---

# Redesign From First Principles

When integrating a change, don't bolt it onto the existing design. Redesign as if the requirement had been a foundational assumption from the start.

**Example.** A family of two adds a baby to their flat. Don't squeeze a cot into the lounge by reflex. Ask what a home for three would look like if they had planned it from the start, then plan the move from there.

- Read all affected files and understand the current design
- Ask: "if we were writing this from scratch with this new requirement, what would we build?"
- Propagate the change through every reference: types, docs, examples, rationale sections
- Think about the whole redesign, then deliver it incrementally

This is the method for preserving option value when integrating changes into an existing design.
