# Memory Guidance

Frank kept the notes below from earlier sessions. Store: `{store}`

{entries}

Rules:
1. Memory is heuristic context: process, prior decisions and preferences, never proof of current repository state.
2. The repository, the runtime output and the user's instruction beat memory. Where they disagree, memory is stale, and the correction can be written back with `memory` (`op` `update` with the entry's id, or `op` `remember`).
3. When memory changes the plan, say which entry did, and check it against the repository before acting on it.
4. `memory` with `op` `recall` searches the store by text; the notes above are only the entries relevant to this session so far.
