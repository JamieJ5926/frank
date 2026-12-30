# Print-mode flags

These flags parse in the `frank` binary and take effect in text print mode (`frank -p`, a bare message at a terminal, or piped stdin with no positional words; outside a terminal a prompt takes `-p`). Each one overrides a settings value for that run only. Where the default is "settings", the run uses the value the settings files give.

| Flag | Default | What it does in print mode |
| --- | --- | --- |
| `--system-prompt TEXT` | none: the built-in prompt, with `SYSTEM.md` if present | Replaces the preamble, tools and rules sections of the system prompt. `TEXT` may be a path to a file. |
| `--append-system-prompt TEXT` | none: the root addendum `roles/root/append.md`, if present | Appends text to the system prompt in place of the root addendum (`roles/root/append.md`). Repeatable, in order. |
| `--no-tools` (`-nt`) | off; settings `defaultTools` | Disables every tool, MCP tools included. |
| `--no-builtin-tools` (`-nbt`) | off; settings `defaultTools` | Disables the built-in tools; MCP tools stay enabled. |
| `-t`, `--tools NAMES` | settings `defaultTools` | Enables only the named built-in tools, replacing `defaultTools`. Comma-separated; `*` globs and `mcp__` names are accepted. |
| `--exclude-tools NAMES` (`-xt`) | empty | Removes the named tools after `--tools` or `defaultTools`. Comma-separated. |
| `--allow POLICY` | settings `tools.allow` (`all`) | Sets the tool policy for the run: `all`, `read-only`, `none`, or a comma list of built-in tool names. `tools.deny` still applies. Conflicts with `--read-only`. |
| `--read-only` | off | Offers only `read`, `grep`, `find` and `ls`. Shorthand for `--allow read-only`. |
| `--read-root DIR` | settings `tools.readRoots` (empty: any absolute path readable) | Lets `read` open paths outside the working directory under `DIR`, or `any`. Repeatable; adds to `tools.readRoots`. |
| `--approval-mode MODE` | settings `tools.approvalMode` (`project`) | Sets the approval mode for the run: `always-ask`, `write`, `project` or `yolo`. A call that would ask is refused, since print mode has nobody to answer (see [tools.md](tools.md#when-frank-asks)). |
| `--no-approve` (`-na`) | off | Does not trust this project: its `settings.toml`, `SYSTEM.md`, `roles/root/`, `mcp.json`, `skills` and `prompts` are ignored for the run. Conflicts with `--approve`. |
| `--no-mcp` | off | Runs without MCP servers; built-in tools stay on. |
| `--no-context-files` (`-nc`) | off | Does not load `AGENTS.md` or other project context files into the system prompt. |
| `--no-skills` (`-ns`) | off | Does not load skills. |
| `--no-prompt-templates` (`-np`) | off | Does not load prompt templates. |
| `--no-themes` | off | Uses the built-in look; themes are not loaded. |
| `--no-extensions` (`-ne`) | off; settings `extensions.ts` (`true`) | Does not load TypeScript extensions. Sets `extensions.ts` to false for the run. |
| `--advisor` | off; settings `advisor.enabled` (`false`) | Runs a read-only advisor review after each completed turn, when `modelRoles.advisor` resolves. |
| `--no-session` | off | Runs without a session file: nothing is saved. The run also skips the pre-reply principles call, the history block, the settings-driven advisor review (`--advisor` still runs it) and the tool-use interrupt. |
| `--plan` | off | Starts the run in plan mode: read-only tools plus the plan instruction, as `/plan`. |
| `--plan-yolo` | off | Plans the one message given with `-p` or as an argument, with read-only tools, then runs the execution turn in the same session. Takes one message, not a value. Conflicts with `--goal`. |
| `--plan-yolo-into ID` | settings `plan.costModel` when the dial is `cost`, else the planning model | Model for the execution turn of `--plan-yolo`. Needs `--plan-yolo`. |
| `--dial speed\|cost` | settings `plan.dial` (`speed`) | Speed or cost dial for the execution turn of `--plan-yolo`: `speed` runs it on the planning model, `cost` on `plan.costModel`. Needs `--plan-yolo`. |
| `--prewalk` | off | Starts the run on `prewalk.model` (settings.md) and hands over to the run's own model at the first successful call of a tool in `prewalk.switchOn`, or after `prewalk.maxCalls` model replies. Refused when `prewalk.model` is empty. Needs a message or piped input. Conflicts with `--plan-yolo`. |
| `--goal OBJECTIVE` | off | Works on `OBJECTIVE` as a goal: bounded rounds, each ending in a handoff that is checked before the next round, and a round can also end `blocked` when its handoff names outside input the goal needs. A round starts only after the run's running child agents and background jobs have settled (services excluded); jobs are waited for at most `goal.backgroundWaitSecs`, then the round starts with the job still running. `goal.maxRounds` and `goal.maxTurnsPerRound` set the bounds. `goal.maxIdleRounds` rounds in a row without a tool call end the goal `idle`. Takes no message, `@file` or piped stdin. Conflicts with `--plan-yolo`. |
| `--verbose` | off | Stderr prints `verbose: debug log at <path>` at start, naming the daemon log (`daemon.log` under the daemon directory). The run then writes its start line there, stamped with a timestamp: `frank: verbose: build <sha> agent <dir>`. On exit the exit line goes to that log instead of stderr. It adds no debug-level lines: the process log has no levels. |

The `--prewalk` pass state is kept in the session file as `prewalk_pass` entries: `walking` with `seat`, `seatThinking` and `calls`, or `handedOver` with reason `edit`, `cap`, `picked` or `resumed`. A session killed during the pass and continued with `--prewalk` goes on with its count and hands over to the seat; continued without the flag it runs on the seat at once. A session gets one pass. `--model` names the seat, and a `/model` pick ends the pass. `--prewalk` is not usable on a session the daemon holds.

`@file` arguments name files only; the `@dir/` folder listing is a chat feature (settings.md `chat.folderMentionMaxEntries`).

## Signals and exit codes

SIGHUP, SIGINT or SIGTERM that cuts a print or json run's turn short makes it exit 129, 130 or 143, and stderr prints `frank: stopped by SIG...`. A signal that arrives after the run finished, while it waits for the session archive, ends the wait and keeps the run's own code, 0 or 1.

## Profile

A print run with neither `--profile` nor `FRANK_PROFILE` takes the profile the `printProfile` setting names. Its default is `print` (`assets/profiles/print/profile.toml`), which sets `tools.deny` to `["task"]` and `prompt.skills` to `false`, so the first request carries fewer input tokens. `--profile` and `FRANK_PROFILE` still win, and `printProfile = ""` makes print runs follow `activeProfile` again. A print run that continues or names an existing session (`-c`, `--session`, `--fork`, `--session-id`) keeps that session's own profile; only a run that opens a new session takes `printProfile`. A profile's `tools.deny` adds to the deny list the settings layers set and never re-allows a tool they deny; the other arrays a profile sets still replace the layered ones. For the `printProfile` pin, a bare message counts as a print run but piped stdin alone does not: a run fed only on stdin takes print isolation (below) without taking `printProfile`. The chat screen keeps its own profile. A daemon session a print run opens runs the same profile, and so does a lane that run spawns. `--profile lean` is unchanged.

A `-p`/print run is not the root chat: it has no hub id `root`, it gets no todo reminder, and it does not share the root chat's workspace todo list. That holds however the run got its message (`-p`, a bare message, or piped stdin) and whether or not it continues or names an existing session (`-c`, `--session`, `--fork`, `--session-id`): such a run keeps that session's own profile, but it still does not mount as root, get todo reminders, or touch the workspace todo list. Use `--no-session` for a run that must leave nothing saved. A print run's prompt (`-p`) on a session whose chat is already loaded in the daemon gets no todo reminder and no `tools.redirectWithoutTool` tool-use interrupt; an interactive prompt on the same chat still does.

## Chat screen

`--allow`, `--read-only` and `--read-root` need print mode. Without a message, `-p` or piped stdin, `frank` refuses them with an argument-conflict error, because the chat screen runs on the daemon, which builds its tool gate from settings.
