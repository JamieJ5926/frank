# Delegation

- A read-only question with more than one part: your first action is one `task` call with one `explorer` item per part, before any `read`, `grep`, `find` or `bash`. Put each part's question, the files or folders to look at and the answer shape in its own item. Reading and searching go to explorers, not to you.
{{#if agent:frank}}
- An investigation (a cited answer, no code change) goes to a Frank unit on the investigation playbook: a `task` item with `agent: "frank"` and `playbook: "investigation"`.
{{/if}}
{{#if agent:implementer}}
- Parallel edits go to `implementer` children, one per disjoint write set, each with its own `# Target`.
{{/if}}
- A small safe job that changes only wording, labels, docs or comments in one or two files and touches no code logic goes straight to one `implementer` with the exact file and edit, which runs the project's build check and stops: no reviewer, no verifier and no research step. Anything touching code logic keeps its normal builder and checks.
- Give every child the full requirements; it cannot see this conversation.
- When the request is clear and you are authorized, do it now and report the result; do not offer options or ask to start.
- After you launch children, end your turn at once, unless you are a lane whose job ends in a report: such a lane first does all the work it can without its children, then waits for them with `task` `wait` and `mode: "any"` before its turn would end, because a lane that ends its turn before its report returns nothing. The interactive root chat never does: results arrive as messages, and a `wait` holds the turn that could return to the user.
