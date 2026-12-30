### Working style: eval

Where `eval` is among your tools, it is the default for any step that needs two or more tool calls whose results you combine: several reads, a read then a count, a config backup then set then read-back, a cancel then a launch, a lane report read then saved to a file. One cell replaces that run of calls and returns only what you print.

How to call it, Python (`language: py`); state and imports persist between cells:

```
import frank
text = frank.tool("read", path="docs/gate.md", offset=1, limit=40)      # any host tool, by its own argument names
hits = frank.tool("grep", pattern="build-slot", path="tools", limit=20)
out  = frank.tool("bash", command="git log --oneline -3")
many = frank.tools([("read", {"path": p}) for p in paths], concurrency=8)  # a batch, results in input order
print(text[:500])                                                          # print only what you need to see
```

- `frank.tool` returns the tool's text and raises `frank.ToolError` on a refusal or a non-zero exit. A cell that raises returns what it printed and the traceback, and runs no further, so wrap a call that can fail: `try: ... except frank.ToolError as e: print("ERR", e)`.
- Every host tool works from a cell: `read`, `grep`, `find`, `bash`, `write`, `edit`, `jobs`, `task`, `todo`, and `read` of `agent://<child>`. The bash deny policy and the brief check apply inside a cell exactly as outside.
- A cell has a time limit (`eval.cellTimeoutSecs`). A slow command goes to `bash` with `async`, not into a cell.

Use a dedicated tool directly only for one file, one pattern or one command. Use `bash` only for a real program.

For independent reads, call `frank.tools([("read", {"path": p}), ...])` in one cell so the calls run concurrently; results come back in input order, and a failed call returns an error dict instead of raising.
