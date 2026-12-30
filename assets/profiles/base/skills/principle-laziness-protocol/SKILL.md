---
name: principle-laziness-protocol
description: "Apply when refactoring, judging diff size, or tempted to add abstractions, layers or signal threading."
condition: ["(?i)\\b(?:I['’](?:ll|m going to|m about to|d rather)|I (?:will|should|can|plan to|want to|need to|am going to)|let me|let['’]s|we['’]ll|we (?:should|could|can|need to|will)|(?:plan|next|next step|approach):|time to)(?: (?:also|now|first|then|just|instead|probably))? (?:refactor|simplify)(?:[\\s,;:)!?]|\\.(?:\\s|$)|$)", "(?i)\\b(?:I['’]m|I am|we['’]re|we are)(?: (?:also|now|first|then|just))? (?:refactoring|simplifying)(?:[\\s,;:)!?]|\\.(?:\\s|$)|$)", "(?:^|\\n|[.!?] )(?:Refactoring|Simplifying|Threading) (?:it|this|that|the|these)\\b", "(?i)\\b(?:I['’](?:ll|m going to|m about to|d rather)|I (?:will|should|can|plan to|want to|need to|am going to)|let me|let['’]s|we['’]ll|we (?:should|could|can|need to|will)|(?:plan|next|next step|approach):|time to)(?: (?:also|now|first|then|just|instead|probably))? (?:add|introduce|create|write|extract|put|insert)\\b[^.\\n]{0,50}\\s(?:wrappers?|abstractions?|indirections?|shims?|(?:abstraction |wrapper |adapter |extra |new )layer)(?:[\\s,;:)!?]|\\.(?:\\s|$)|$)", "(?i)(?:\\b(?:I['’]m|I am|we['’]re|this|that) |(?:^|\\n|[.!?:] ))(?:adding|introducing|adds|introduces) (?:a|an|another|one more)\\b[^.\\n]{0,40}\\s(?:wrappers?|abstractions?|indirections?|shims?|(?:abstraction |wrapper |adapter |extra |new )layer)(?:[\\s,;:)!?]|\\.(?:\\s|$)|$)", "(?i)\\b(?:I['’](?:ll|m going to)|I (?:will|should|can|am going to)|let me|let['’]s|we['’]ll|we (?:should|could|can)|plan:)(?: (?:also|now|first|then|just))? wrap (?:it|them|this|that|these|(?:the|each|every) [\\w-]{1,30}) (?:in|with) (?:a|an)\\b", "(?i)\\b(?:the|this|that) (?:wrapper|abstraction|indirection)(?: layer)? (?:is not needed|isn['’]t needed|is unnecessary|can go(?:[\\s,;:]|\\.(?:\\s|$)|$))", "(?i)\\b(?:I['’](?:ll|m going to)|I (?:will|should|can|need to|am going to)|let me|let['’]s|we['’]ll|we (?:should|could|can|need to|will)|plan:)(?: (?:also|now|first|then|just|instead))? (?:thread|plumb|pass)\\b[^.\\n]{0,50} through (?:the |all |every |each |several |both )?(?:[\\w-]{1,30} ){0,2}(?:layers?|types?|schemas?|pipelines?|callers?|stack|structs?)\\b", "(?i)\\b(?:I['’](?:ll|m going to)|I (?:will|should|can|need to|am going to)|let me|let['’]s|we['’]ll|we (?:should|could|can|need to|will)|plan:)(?: (?:also|now|first|then|just|instead))? (?:thread|plumb)\\b[^.\\n]{0,50} through(?:[\\s,;:)!?]|\\.(?:\\s|$)|$)"]
scope: "text"
alwaysApply: false
---

# Laziness Protocol

Writing code is cheap for you, which makes over-engineering easy. Counter it by borrowing a human maintainer's fatigue. Aim for the most result with the least code and complexity.

- **Prefer deletion.** When asked to refactor or improve, look for removals before additions.
- **Maintain a flat call hierarchy.** Avoid deep call chains. A rich interface that hides substantial work is not a deep call chain. If answering a question requires tracing through more than 3 files or layers, flatten it.
- **Consolidate decisions.** Do not repeat the same choice in several places. Put it behind one source of truth and pass the result as a simple flag.
- **Minimize the diff.** Make the smallest change that solves the problem. Fewer lines beat "elegant" boilerplate.
- **Question the threading.** If a task asks you to pass a new signal through types, schemas, pipelines, or similar layers, stop and look for a more direct path.
- **Sweat the small leaks.** Remove tiny pass-throughs, representation leaks, and duplicated choices before they spread. Small leaks compound into permanent coordination costs.

**Prime directive:** If a human developer would find the code exhausting to maintain, it is a bad solution. Be lazy. Stay simple.
