---
name: principle-fix-root-causes
description: "Apply when debugging. Trace each symptom back to the first place the system went wrong and fix it there. A guard is a fix only when the state it handles is legitimate."
condition: ["(?i)(?:\\bI['’]ll|\\bI will|\\blet me|\\blet['’]s|\\bwe(?:['’]ll| will| should| can| could)|\\bI(?:['’]m| am)(?: going to)?|\\bI (?:can|could|would|should|plan to)|\\bI['’]d|\\bplan:|\\b(?:the )?(?:fix|plan) is to)[^.\\n]{0,40}?\\b(?:add|adding|use|apply|put|insert|wrap(?:ping)?[^.\\n]{0,30}? (?:in|with)|try|write|ship|choose|pick) (?:a|an|another|some|one) (?:[\\w'’-]{1,30} ){0,2}?(?:work-?arounds?|band-aids?|stopgap|hack|hotfix|retry|retries|guard|null check|nil check|fallback|sleep|delay|special[- ]case|try/(?:catch|except)|suppression)(?:$|[\\s,.;:)!?])", "(?i)(?:\\bI['’]ll|\\bI will|\\blet me|\\blet['’]s|\\bwe(?:['’]ll| will| should| can| could)|\\bI(?:['’]m| am)(?: going to)?|\\bI (?:can|could|would|should|plan to)|\\bI['’]d|\\bplan:|\\b(?:the )?(?:fix|plan) is to)(?: just| simply| quickly| temporarily){0,2} (?:(?:not )?suppress(?:ing)?|swallow(?:ing)?|silenc(?:e|ing)|mute|paper over|work(?:ing)? around|special-case|hard-?code around|(?:catch and )?ignor(?:e|ing) (?:the|this|that) (?:[\\w'’-]{1,30} )?(?:error|warning|failure|exception|panic)|(?:patch|mask|hide|handle|treat)(?:ing)? (?:just |only )?the symptom|retry (?:the )?flaky)(?:$|[\\s,.;:)!?])", "(?i)(?:^|[\\s(])(?:work-?arounds?|band-aids?) (?:is|are) (?:fine|ok|okay|acceptable|good enough|enough)\\b", "(?i)(?:^|[\\s(])(?:as a (?:quick )?(?:work-?around|band-aid|stopgap)|points? (?:at|to) a (?:work-?around|band-aid))(?:$|[\\s,.;:)!?])", "(?i)(?:^|[.!?]\\s)adding (?:a|an|another|some|one) (?:[\\w'’-]{1,30} ){0,2}?(?:work-?arounds?|band-aids?|stopgap|hack|hotfix|retry|retries|guard|null check|nil check|fallback|sleep|delay|special[- ]case|try/(?:catch|except)|suppression)(?:$|[\\s,.;:)!?])", "(?i)(?:^|[.!?]\\s)wrapping [^.\\n]{0,40}? (?:in|with) (?:a|an|another|some|one) (?:[\\w'’-]{1,30} ){0,2}?(?:work-?arounds?|band-aids?|stopgap|hack|hotfix|retry|retries|guard|null check|nil check|fallback|sleep|delay|special[- ]case|try/(?:catch|except)|suppression)(?:$|[\\s,.;:)!?])", "(?i)(?:^|[.!?]\\s)(?:suppressing|swallowing) (?:the|this|that|its|a|an) (?:[\\w'’-]{1,30} ){0,2}?(?:error|warning|failure|exception|panic)s?(?:$|[\\s,.;:)!?])"]
scope: "text"
alwaysApply: false
---

# Fix Root Causes

When debugging, fix the fault where it first went wrong, not where it surfaced: the root cause is the first wrong decision, or the first unhandled state.

- Reproduce first. Ask "why" at each step until the answer is a wrong decision in the code.
- When stuck, instrument and read the actual error and state. Do not guess.
- Ask whether the triggering state is legitimate. If it may occur, handle it where the code broke. If it should never exist, find what produced it: a check where it broke hides the bug. Guards, retries, swallowed errors, clamped values and discarded state are the usual hiders.
- Fails only after a restart: suspect persisted state first (config, caches, lock files, serialized state).
- Check the pattern, not just the instance; fix every place with the same fault.
- A workaround that needs a paragraph-long comment is wrong code: fix the code, not the comment.
- If the deciding fact took a deep dig, propose the cheap, always-on signal that would have shown it at first look.
