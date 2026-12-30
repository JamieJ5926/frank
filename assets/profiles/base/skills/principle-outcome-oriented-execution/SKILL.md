---
name: principle-outcome-oriented-execution
description: "Apply during planned rewrites with explicit phase boundaries."
condition: ["(?i)(?:\\b(?:i['’]ll|i will|i['’]m going to|i am going to|i plan to|we['’]ll|we will|we should|we can|we need to|let me|let['’]s|going to|plan is to)|\\bplan:)(?:\\s{1,3}(?:first|then|now|also|just|incrementally|gradually|start|begin|by|finish|remove|or|and)){0,4}\\s{1,3}(?:migrate|migrating|port the)(?:[\\s,.;:)!?]|$)", "(?i)(?:^|[\\s(])(?:migrat(?:e|es|ing|ion)|rewrit(?:e|ing)|port(?:ing)?|cutover)\\s(?:[^.\\n]{0,50}?\\s)?in (?:(?:two|three|four|five|several|multiple|[2-9]) )?(?:phases|stages|steps)(?:[\\s,.;:)!?]|$)", "(?i)\\b(?:phased (?:migration|rewrite|cutover)|(?:i['’]m|i am|we['’]re|we are) (?:planning|starting) (?:a|the) (?:[a-z]{1,30} )?(?:migration|rewrite)|phase (?:1|one) of the (?:migration|rewrite))(?:[\\s,.;:)!?]|$)", "(?i)\\b(?:add|adding|keep|keeping|introduce|introducing|leave|leaving|write|writing)\\s{1,3}(?:(?:a|an|the|some)\\s{1,3})?(?:(?:temporary|transitional|interim|throwaway)\\s{1,3}(?:(?:compat\\w{0,20}|compatibility)\\s{1,3})?(?:shim|layer|adapter|wrapper|alias|code|path|bridge)|(?:backwards?[- ])?(?:compat|compatibility)\\s{1,3}(?:shim|layer|adapter|wrapper|alias|code|path))s?(?:[\\s,.;:)!?]|$)", "(?i)\\b(?:keeping|leaving|(?:i['’]ll|i will|we['’]ll|we will|we should|we can|let me|let['’]s|going to|plan:) (?:keep|leave)) the old [^.\\n]{0,50}?\\b(?:while|until|alongside)\\b", "(?i)(?:^|\\s)(?:the|a|an|this|that) (?:transitional|intermediate) (?:state|step)(?:[\\s,.;:)!?]|$)"]
scope: "text"
alwaysApply: false
---

# Outcome-Oriented Execution

Optimize for the intended, verifiable end state rather than preserving smooth intermediate states.

**Why:** Keeping every intermediate step fully stable often creates temporary compatibility code that becomes long-lived debt. Converge on the target architecture and prove correctness at explicit verification boundaries.

**Core rule:**
- Prioritize end-state integrity over transitional stability
- Intermediate breakage is acceptable when it is planned, scoped, and reversible

**Guardrails:**
- Use this for planned rewrites and migrations with explicit phase boundaries
- Declare where temporary breakage is acceptable
- Keep high-signal checks for actively touched areas while migrating
- Require full static and runtime verification at plan completion
