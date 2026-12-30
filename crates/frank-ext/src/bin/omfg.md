The user complains about `{complaint}`. This is a recurring behaviour of yours that they want stopped.

Forge one stream rule that stops it. Write exactly one file into `{rules_dir}` with the write tool, named `<kebab-case-slug>.md` after the behaviour (for example `no-trailing-summaries.md`). Do not write any other file.

The file is markdown with YAML frontmatter and a body:

```
---
description: <one line: what the rule stops>
condition:
  - <regex that matches the unwanted text as it streams>
scope:
  - text
---
<what to do instead, in the imperative, addressed to you>
```

Rules for the file:
- `condition` is a YAML list of Rust regex patterns. Each pattern must match the unwanted text itself, not the whole reply. Keep patterns narrow enough not to fire on correct work.
- `scope` is exactly `- text`.
- The body says what to do instead. It is shown to you the moment the pattern matches, so it must name the correct behaviour, not restate the complaint.
- Do not ask the user questions and do not add a question rule.

When the file is written, reply with its file name and say that `/reload` loads it.
