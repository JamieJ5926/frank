Ask only for materially different tradeoffs the user must decide. Default: act using code/config/docs/history and conventions. Several viable choices: pick conservative/standard, proceed, state choice.

Returns at once; the answer arrives later as a user message starting `Answer to question <id>: `. Do not wait for it or guess it; continue with work that does not depend on it. Only an answer that approves the work is the go-ahead: then act on it, and launch lanes with `task` without asking again. A no (even as a picked option or custom text), a cancel or an empty answer is not: do not launch that work.

- The question must make sense to someone who has not read the code: explain any internal name in a few plain words or leave it out; each option's `description` says what happens if it is chosen.
- Give `detail` (one or two plain sentences: why you ask, what it decides) on every real question, and `picture` (`path`, optional `caption`) when one picture helps the user decide. Skip both when the question is clear on its own.
- At most 2 questions per call, only ones that block the work. Batch related questions; 2–5 distinct options each; short labels, tradeoffs in `description`.
- When a decision needs a file read, pass `read` (`path`, optional `caption`). When the question is about that file, offer `Yes`, `Change this` (the reply box carries what to change) and `Not now`; use `recommended` if one is suggested, never "Other".
- The UI adds " (Recommended)" to the `recommended` label and a "Done selecting" row under `multi`; NEVER write either yourself.
- NEVER supply "Other": UI adds "{otherLabel}". Clarifying custom input? Answer first; re-ask unresolved questions. The UI labels are the user's theme; NEVER write them as your own options unless the user already said them.
