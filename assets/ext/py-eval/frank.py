"""Host tools and file helpers for python cells.

`frank.tool(name, **arguments)` calls a host tool and returns its text, or raises ToolError.
Cells also see the builtins `display` (runner.py), `read`, `write`, `env` and `output`
(defined below, installed into `builtins` by runner.py).

The kernel sets `_bridge` before the first cell. The bridge returns the host's
result object, or raises ToolError when the host answers with an RPC error.
"""

import os
import time


NOT_IN_CELL = "frank.tool is only available inside a cell"


class ToolError(Exception):
    """Raised by frank.tool when the host reports an error."""


_bridge = None
# The host's concurrency lookup: a list of {"name", "arguments"} in, {"safe": [bool]} out.
_concurrency = None
# loop.maxParallelToolCalls, set by runner.py from --max-parallel-tool-calls.
_max_parallel = None


def tool(name, **arguments):
    if _bridge is None:
        raise ToolError(NOT_IN_CELL)
    result = _bridge(name, arguments)
    text = "".join(
        block.get("text", "")
        for block in result.get("content", [])
        if block.get("type") == "text"
    )
    if result.get("isError"):
        raise ToolError(text)
    return text


def _run_call(name, arguments):
    started = time.monotonic()
    try:
        outcome = tool(name, **arguments)
    except Exception as exc:
        outcome = {"tool": name, "error": str(exc)}
    elapsed_ms = (time.monotonic() - started) * 1000
    status = "error" if isinstance(outcome, dict) else "ok"
    print(f"{name} {status} {elapsed_ms:.0f} ms")
    return outcome


def _safe_flags(calls):
    """Ask the host which of `calls` may run beside the others: one flag per call, in input order.

    When the host refuses the lookup, every call is treated as unsafe, so the batch still runs one
    call at a time and each call answers for itself, as a failed call does."""
    try:
        answer = _concurrency([{"name": name, "arguments": arguments} for name, arguments in calls])
    except ToolError:
        return [False] * len(calls)
    flags = answer.get("safe", [])
    if len(flags) != len(calls):
        raise ToolError("host answered the concurrency lookup with the wrong number of flags")
    return flags


def _segments(safe):
    """Runs of call indices in input order. A call the host marks unsafe is a run of its own, so it
    runs alone and the calls before it finish first; the safe calls between two unsafe ones share a run."""
    run = []
    for index, flag in enumerate(safe):
        if flag:
            run.append(index)
            continue
        if run:
            yield run
            run = []
        yield [index]
    if run:
        yield run


def tools(calls, concurrency=None):
    """Run `calls`, a list of (name, arguments) pairs, and return their results in input order.

    Each item is the host's text, or {"tool", "error"} when that call failed. A call the host marks
    unsafe runs alone, after the calls before it, as the model's own batch does; safe calls run
    together. Calls whose `path` argument matches run one after another in input order. At most
    `concurrency` calls run at once, and never more than loop.maxParallelToolCalls.
    """
    if _max_parallel is None:
        raise ToolError(NOT_IN_CELL)
    if concurrency is not None and concurrency < 1:
        raise ValueError("concurrency must be at least 1")
    if not calls:
        return []
    limit = _max_parallel if concurrency is None else min(concurrency, _max_parallel)
    results = [None] * len(calls)

    def run_group(indices):
        for index in indices:
            name, arguments = calls[index]
            results[index] = _run_call(name, arguments)

    import concurrent.futures

    for segment in _segments(_safe_flags(calls)):
        groups = {}
        for index in segment:
            arguments = calls[index][1]
            path = arguments.get("path") if isinstance(arguments, dict) else None
            groups.setdefault(("path", path) if path is not None else ("call", index), []).append(index)
        with concurrent.futures.ThreadPoolExecutor(max_workers=min(limit, len(groups))) as pool:
            for future in [pool.submit(run_group, indices) for indices in groups.values()]:
                future.result()
    return results


def read(path, offset=1, limit=None):
    """Return lines from 1-indexed `offset`, at most `limit` lines. Relative paths resolve against the kernel cwd."""
    with open(path, encoding="utf-8") as handle:
        lines = handle.readlines()
    start = max(0, offset - 1)
    if limit is None:
        return "".join(lines[start:])
    return "".join(lines[start : start + max(0, limit)])


def write(path, content):
    """Write `content` to `path`, creating parent directories. Returns the absolute path written."""
    import pathlib

    target = pathlib.Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")
    return target.absolute()


def env(key=None, value=None):
    """No key: sorted dict of the environment. Key and value: set it and return value. Key alone: get it."""
    if key is None:
        return dict(sorted(os.environ.items()))
    if value is not None:
        os.environ[key] = value
        return value
    return os.environ.get(key)


def output(*ids, offset=None, limit=None):
    """Read Frank read handles (for example spill file names) through the host read tool.

    One id returns its text. Several ids return a list of {"id", "content"} dicts.
    """
    if not ids:
        raise ValueError("output needs at least one id")
    window = {}
    if offset is not None:
        window["offset"] = offset
    if limit is not None:
        window["limit"] = limit
    contents = [tool("read", path=output_id, **window) for output_id in ids]
    if len(ids) == 1:
        return contents[0]
    return [{"id": output_id, "content": text} for output_id, text in zip(ids, contents)]
