---
name: principle-migrate-callers-then-delete-legacy-apis
description: "Apply when a new internal API arrives while old callers exist."
condition: ["(?i)(?:(?:^|[\\s(])(?:i['’]ll|i will|i['’]m going to|i am going to|i plan to|i['’]d|i can|i could|let me|let['’]s|we['’]ll|we will|we should|we can|we could|plan:)\\s{1,3}(?:(?:just|also|then|now|first|temporarily|probably)\\s{1,3})?|(?:^|[.!?:;]\\s{1,3}|[-*] ))(?:keep|keeping|leave|leaving|retain|retaining|preserve|preserving)\\s(?:[^.\n]{0,50}?\\s)?(?:(?:compat|compatibility|back(?:ward)?s?[- ]compat(?:ible|ibility)?|legacy|deprecated|old (?:api|path|function|method|name|signature|constructor|flag|field|command|endpoint|interface|helper|format|entry ?point|caller|one)s?)|shims?)(?:[\\s,.;:)!?]|$)", "(?i)(?:(?:^|[\\s(])(?:i['’]ll|i will|i['’]m going to|i am going to|i plan to|i['’]d|i can|i could|let me|let['’]s|we['’]ll|we will|we should|we can|we could|plan:)\\s{1,3}(?:(?:just|also|then|now|first|temporarily|probably)\\s{1,3})?|(?:^|[.!?:;]\\s{1,3}|[-*] ))(?:add|adding|introduce|introducing|write|writing)\\s(?:[^.\n]{0,50}?\\s)?(?:compat|compatibility|back(?:ward)?s?[- ]compat(?:ible|ibility)?|legacy|deprecated|old (?:api|path|function|method|name|signature|constructor|flag|field|command|endpoint|interface|helper|format|entry ?point|caller|one)s?)(?:[\\s,.;:)!?]|$)", "(?i)(?:^|[\\s(])(?:(?:compat|compatibility|back(?:ward)?s?[- ]compat(?:ible|ibility)?|legacy|deprecated|old (?:api|path|function|method|name|signature|constructor|flag|field|command|endpoint|interface|helper|format|entry ?point|caller|one)s?)|shims?)\\s(?:[^.\n]{0,40}?\\s)?(?:stays? (?:for now|until|around|in place)|(?:can|will|should) (?:stay|remain)|(?:can|will) (?:go|be (?:removed|deleted|dropped)) (?:after|once|later|when|in a follow))(?:[\\s,.;:)!?]|$)", "(?i)(?:^|[\\s(])(?:remove|delete|drop|retire)\\s(?:[^.\n]{0,20}?\\s)?(?:(?:compat|compatibility|back(?:ward)?s?[- ]compat(?:ible|ibility)?|legacy|deprecated|old (?:api|path|function|method|name|signature|constructor|flag|field|command|endpoint|interface|helper|format|entry ?point|caller|one)s?)|shims?)\\s(?:[^.\n]{0,30}?\\s)?(?:once|after|later|in a follow[- ]?up)(?:[\\s,.;:)!?]|$)", "(?i)(?:^|[\\s(])callers?\\s(?:[^.\n]{0,30}?\\s)?(?:can|will) (?:move|migrate|switch|be migrated) (?:later|over time|gradually|in a follow[- ]?up)(?:[\\s,.;:)!?]|$)"]
scope: "text"
alwaysApply: false
---

# Migrate Callers Then Delete Legacy APIs

When we decide a new API is the right design, migrate callers and remove the old API in the same refactor wave instead of preserving compatibility layers.

**Rule:**
- Do not keep legacy API paths alive only because internal callers still exist
- Inventory callers, migrate them, and delete the old API immediately
- Treat temporary adapters as exceptional and time-boxed, not default architecture
- Update tests to assert the new contract, and delete tests that only protect pre-refactor implementation details

**When this applies:**
- No external users depend on backward compatibility
- The project can absorb coordinated breaking changes
- The new API is part of a simplification or refactor initiative

Keeping both old and new APIs creates dual-path complexity, slows cleanup, and makes the codebase feel append-only.
