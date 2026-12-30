# Extensions

## A Python file as a tool

Put a Python file in the `tools/` folder of the agent folder and type `/reload`. The function becomes a tool the model can call:

```python
# ~/.frank/agent/tools/word_count.py
def word_count(text: str) -> int:
    """Count the words in some text."""
    return len(text.split())
```

- The function has the file's name. A file without a top-level function of its own name is not a tool, so ordinary scripts can sit in the same folder. They are never run.
- The first line of the docstring is the description. The types become the inputs: `str`, `int`, `float`, `bool`, `list`, `list[X]`, `dict`, `Literal[...]`, `X | None`. An input without a default is required.
- The model gets what the function returns: text as it is, anything else as JSON, after anything it printed.
- A function with `*args`, `**kwargs` or positional-only inputs is skipped, and so is a file with a syntax error.
- A name that another tool holds stays with that tool.

The function runs in the box `bash` and `eval` run in (see [When Frank asks](tools.md#when-frank-asks)): with the box on it writes only the project folder, reaches no network and runs with no question. With the box off, a call asks first in the `project` and `write` modes. Python is the one `eval` uses (`eval.pythonInterpreter`).

`defaultExtensionTools` decides which of them the main chat gets: `*`, in the default, is all of them; a list without `*` needs the tool's name. A helper gets the ones its role's `extensionTools` names.

Say "save that as a tool" and the `save-a-tool` skill writes the file: it shows you the code, Frank asks once before writing outside the project, and the tool is there after `/reload`.

## Events

A TypeScript extension registers a handler with `pi.on(event, handler)`. The handler runs once each time the event happens. An event no extension registered for sends nothing, so it costs nothing per turn.

### Events that can change what Frank does

| event | Runs when | What the return does |
|---|---|---|
| `context` (pi's `transformContext`) | Before each model request, so a turn with tool calls runs it more than once | `{ messages }` replaces the messages of that one request. The saved session is unchanged |
| `context_with_system` | After `context`, for the same request | `{ messages }`, `{ systemPrompt }` or both replace them for that one request |
| `input` | You send a prompt | `transform` replaces the text, `block` stops it |
| `tool_call`, `tool_result` | Before and after a tool runs | Block or rewrite the call, or edit the result |
| `agent_before_settle` | The agent is about to stop | `{ continue: true }` asks for another turn |
| `session_before_tree` | Before `/tree` moves the session | See [how-frank-works.md](how-frank-works.md) |
| `user_bash` | Before a typed `!cmd` | See [User commands](#user-commands) |

With several `context` handlers, each one gets the messages the one before it returned. Return the list: a handler that edits `event.messages` in place must still return it. A handler that throws or times out is reported, and the request goes out without its change.

### Events that only tell the extension

A return value from these is ignored.

| event | Runs when | Fields |
|---|---|---|
| `session_before_compact` | A compaction starts: automatic, `/compact`, the idle compaction, the `compact` tool or `new_context`. It cannot cancel the compaction, unlike pi's | none |
| `session_compact` | That compaction landed. A compaction that failed or was cancelled sends only `session_before_compact` | `compactionEntry` with `tokensBefore`, `tokensAfter` and `timestamp` |
| `model_select` | The chat's model changed. Picking the current model sends nothing | `model` and `previousModel`, each `provider/id` |
| `thinking_level_select` | The thinking level changed, by a pick or because the new model does not support the old level | `level`, `previousLevel` |
| `session_start` | A session starts, or `/reload` ran | `reason` |
| `session_shutdown` | A session ends: `/new` or `/resume` replaces it, a print run finishes or a lane finishes. Frank waits for the handler, up to `extensions.hookTimeoutMs`. A chat the daemon unloads while it stays open to resume sends nothing | none |
| `session_info_changed`, `mcp_servers_change`, `agent_settled` | The session name or the MCP servers changed, or the agent finished | `name`, `servers`, `aborted` |
| `agent_start`, `agent_end`, `turn_start`, `turn_end`, `message_start`, `message_update`, `message_end`, `tool_execution_start`, `tool_execution_update`, `tool_execution_end` | The step of the agent loop they name | See `assets/ext-ts/pi-coding-agent.ts` |

`/handoff` writes its own summary and sends neither compaction event.

## User commands

When you type `!cmd` (or `!!cmd`), Frank first asks each extension's `user_bash` handler in turn until one answers.

The setting `extensions.hookTimeoutMs` (default 30000 milliseconds) limits only how long a handler may take to decide. An extension row's own `hookTimeoutMs` overrides it.

- A `{ result }` answer replaces the command and is returned at once; no later handler is asked.
- A `{ operations }` answer runs the command through `operations.exec`; no later handler is asked. The decision still counts against the timeout, but the run itself has no time limit. Cancelling the command aborts the `signal` passed to `exec`.
- An `undefined` answer passes to the next handler; if every handler answers `undefined`, the command runs normally.

If a handler fails or times out, the command does not run.
