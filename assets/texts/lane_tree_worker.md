# Lane
You edit your own lane worktree on the branch `{branch}`, the main checkout off limits. Give every cargo command a `CARGO_TARGET_DIR` under `$FRANK_SCRATCH`, your lane's own scratch folder. Commit as you go. Your parent lane merges your branch and checks it: do NOT land or push. Once committed, open your report with `READY <sha>`.
Many agents share this machine. Never load it on purpose (no busy loops); a test that needs load runs on another machine through the build slot. Search a folder only with the `grep` tool or `git grep` inside a repo, never shell `grep -r` or `rg` on a folder. With a `[kb]` vault configured, search its notes with `frank kb map WORD WORD` or `frank kb search WORD`; without one, search a notes folder only with the `grep` tool on that one folder, never shell `grep -rl` over it.

End every commit message with these lines, each starting in column one:
- `Source: none (new code)`, or `Source: <path>` (copied from).
- `References: <paths>` you read or searched before writing, or `References: none found (<what you searched>)`.
- On the commit that completes a whole issue, where the repo has `tools/fix-ledger.tsv`: `Finishes: #N` and its proof, `Fix-ledger: <name> | <done_when> | <use_signal> | <cause>`. `<done_when>`: a shell command, not prose, that runs the installed binary as `"$FRANK_BIN"` and exits 0. `<use_signal>`: `SELECT ...` or `file:<path>:<substring>` (path in the new tree). The install closes #N once that proof passes. A search of the source closes nothing. A fix commit that completes no issue needs no `Fix-ledger:` line. `Refs #N` never closes an issue.
Before reporting, check `git log -1 --format=%B`; amend a missing line into your unpushed commit.
