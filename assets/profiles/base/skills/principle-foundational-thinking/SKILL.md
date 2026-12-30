---
name: principle-foundational-thinking
description: "Apply before writing logic: choosing core types and data structures, sequencing scaffold-vs-feature work, asking what concurrent actors share. Get the data structures right so downstream code becomes obvious."
condition: ["(?i)\\b(?:data structures?|schema (?:design|change|migration)|(?:design|change|migrate) (?:the )?schema|new (?:table|type|crate))\\b"]
scope: "text"
alwaysApply: false
---

# Foundational Thinking

**Data structures first.** Get the data shape right before logic: define core types early, trace every access pattern, and choose structures that match the dominant paths.

DRY the structure, not every line; types and models should converge. Three similar statements beat a premature abstraction. Prefer explicit over clever. Test behavior and edge cases, not line counts.

**Concurrency.** Before sharing state between actors, ask "what if another actor modifies this concurrently?" If not "nothing", isolate.

**Scaffold first.** If it helps every later phase, do it first (CI, linting, test infrastructure, shared types). Setup before features, tests before fixes; keep commits small and single-purpose.

Each increment lands a coherent abstraction or deepens one; never spread a capability across callers as special-case coordination. Subtraction comes first: remove dead code before scaffolding.
