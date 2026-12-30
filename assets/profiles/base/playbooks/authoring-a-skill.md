### Authoring or modifying a skill

## Workers (a brief may override with a `Workers:` line; the brief wins)
Default: no planner; one reviewer on the finished skill, always.

**You own the skill's voice.**

1. Write the SKILL.md after a shipped skill of the same kind, such as `skills/how/SKILL.md`.
2. Validate the skill: frontmatter has `name` and `description`, referenced files exist, cross-skill links resolve.
3. Test cases if structural. Skip if subjective.
{{#if factory}}
4. Land it: commit on your branch, run the repository's gate (CONTRIBUTING.md, 'How a change lands'), then report `READY <sha>`; the lander merges it (no PR).
{{/if}}
{{#if plain}}
4. Finish it: commit the skill on your branch, check that it works, then report the branch or the changed files.
{{/if}}

When in doubt, delete. Keep only prose that changes a decision. Tell it to do the thing and skip the reason. Explain only when the rule is confusing without one. Match tone to scope. Point at structural sources (types, READMEs, config) per the **encode-lessons-in-structure** principle skill. Delegate to other skills by path. Don't restate. A workflow you keep hitting but isn't captured → propose a new skill.

**Reply:** summary of the skill, key design decisions, validation notes.
