---
name: principle-subtract-before-you-add
description: "Apply when sequencing an addition, refactor, or rewrite. Remove dead code, redundant validators, and stub references first, then build on the simpler base."
condition: ["(?im)(?:\\b(?:i['’]ll|i will|i can|i['’]d|we should|should|next i will|next i['’]ll)\\s{1,3}(?:(?:also|then|first)\\s{1,3})?add|(?:^\\s{0,6}(?:[-*]\\s|\\d{1,2}[.)]\\s)?|[,:]\\s|\\b(?:or|and)\\s)add)\\s{1,3}(?:a|an|one|another)\\s{1,3}(?:(?:new|missing)\\s{1,3})?(?:[\\w-]{1,30} ){0,3}?(?:guard|check|rule|flag|setting|config key|key|option|retry|fallback|gate|mode)(?:[,.;:)]|$|\\s{1,3}(?:to|in|for|that|on|so|before|after|as|and|which|when|column|only|right)\\b)", "(?i)\\b(?:new (?:setting|key|option) for|instead (?:we|i) could add)\\b"]
scope: "text"
alwaysApply: false
---

# Subtract Before You Add

When evolving a system, remove complexity first, then build. Default to subtraction: make simplification a continual investment, leaving the design simpler and more capable behind the same or smaller surface.

- Sequence removal before construction; cut before you polish.
- Design for observed usage, not speculative edge cases. No speculative validators, parsers or guards beyond what the spec demands; out-of-spec features (persistence, retry-on-startup, schema migration) drag such guards in.
- Simplify prompts: remove redundant instructions and excessive templates.
- A reference with no novel content: delete it, not stub.
