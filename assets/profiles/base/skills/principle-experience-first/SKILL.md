---
name: principle-experience-first
description: "For product, UX or scope tradeoffs."
condition: ["(?i)\\b(?:i'll|i will|i'm going to|we'll|we will|we're going to|let me|let's)\\b[^\\n.?!]{0,140}\\b(?:ux|user experience|delight|polish|feel of)\\b"]
scope: "text"
alwaysApply: false
---

# Experience First

When implementation convenience conflicts with user delight, choose delight.

- Every feature, control, and option must be justified
- Ship less, ship better (polished experience with three features beats rough one with ten)
- Prototype before committing (design decisions are cheaper in throwaway HTML than production code)
- Get the details right (transitions, alignment, spacing, feedback, error states)
- Tighten the core loop (every feature should serve the central workflow or get out of the way)

**Example.** A library's website makes you fill in a long form before it shows a book's shelf. Cutting the form to one search box, and making the result clear and quick, serves the reader better than adding a chat window nobody uses.

The user is whoever consumes the work. For a UI that is the end user. For a library or an internal API it is the colleague who imports it. The engineer who maintains the code next is a user too. Weigh their experience the same way, and explain impact from their perspective.

Foundations should serve the experience. Foundational thinking governs the *sequence* of work. This principle governs the *target*.
