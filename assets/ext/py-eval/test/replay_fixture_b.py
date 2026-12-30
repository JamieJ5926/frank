#!/usr/bin/env python3
"""Replay the extension side of ext-wire-1 fixture B against the Python kernel.

The fixture is walked in line order. Each H> line is written to the kernel only
after every E> line above it has been read and compared. Exit 0 when every line
matches, 1 on any mismatch, timeout or failed fresh-kernel check, 2 for a usage
or setup error, 3 when the runner file is missing.
"""

import argparse
import collections
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import threading
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_RUNNER = os.path.normpath(os.path.join(HERE, os.pardir, "runner.py"))
CELL_TIMEOUT_SECS = "30"
PROTOCOL_VERSION = "2025-11-25"
SESSION = "<session>"
EXIT_FAIL = 1
EXIT_USAGE = 2
EXIT_NO_RUNNER = 3
EOF = object()
TIMEOUT = object()
EXIT_LINE = re.compile(r"E! exit (-?\d+)$")
INIT_REQUEST = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "frank", "version": "0.1.0"},
    },
}


class FixtureError(Exception):
    pass


class Abort(Exception):
    pass


def _key(value):
    return json.dumps(value, sort_keys=True)


def _dict(value):
    return value if isinstance(value, dict) else {}


def dumps(value):
    return json.dumps(value, ensure_ascii=False)


def parse_fixture(path):
    """Return (line_count, entries); each entry is (line, kind, body)."""
    entries = []
    count = 0
    with open(path, encoding="utf-8") as handle:
        for count, raw in enumerate(handle, start=1):
            text = raw.rstrip("\r\n")
            if text.startswith("#"):
                continue
            if text.startswith(("H> ", "E> ")):
                try:
                    body = json.loads(text[3:])
                except ValueError as exc:
                    raise FixtureError(f"line {count}: not JSON: {exc}")
                entries.append((count, text[:2], body))
            elif text == "H! close-stdin":
                entries.append((count, "H!", None))
            elif (match := EXIT_LINE.match(text)):
                entries.append((count, "E!", int(match.group(1))))
            else:
                raise FixtureError(f"line {count}: unknown line: {text[:80]!r}")
    return count, entries


def parse_line(raw):
    text = raw.decode("utf-8", "replace").rstrip("\r\n")
    try:
        return json.loads(text)
    except ValueError:
        return text


def _is_frank_output(msg):
    return isinstance(msg, dict) and msg.get("method") == "frank/output"


def is_output(msg, call_id):
    return _is_frank_output(msg) and _dict(msg.get("params")).get("callId") == call_id


def _output_text(msg):
    text = _dict(msg.get("params")).get("text")
    return text if isinstance(text, str) else json.dumps(text)


def output_message(call_id, text):
    return {"jsonrpc": "2.0", "method": "frank/output", "params": {"callId": call_id, "text": text}}


def output_shape(msg):
    """A frank/output line with its text blanked: framing and params shape compare (rule 1), the text compares joined (rule 12)."""
    if not isinstance(msg, dict):
        return msg
    params = _dict(msg.get("params"))
    text = params.get("text")
    return {**msg, "params": {**params, "text": "<text>" if isinstance(text, str) else text}}


def normalize(value):
    """Replace every sessionId value with the literal <session> (rule 11)."""
    if isinstance(value, dict):
        return {
            key: SESSION if key == "sessionId" or key.endswith("/sessionId") else normalize(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [normalize(item) for item in value]
    return value


def _as_set(items):
    """Sets compare order-free and without duplicates (rule 3); a non-list is kept as it is, so it never equals a list."""
    if not isinstance(items, list):
        return items
    return sorted({json.dumps(item, sort_keys=True) for item in items})


def ext_caps(frank):
    caps = dict(frank)
    for key in ("hooks", "events", "commands"):
        caps[key] = _as_set(caps.get(key, []))
    roots = _dict(caps.get("roots"))
    caps["roots"] = {key: _as_set(roots.get(key, [])) for key in ("skills", "seats", "themes")}
    return caps


def init_projection(result):
    result = _dict(result)
    caps = _dict(result.get("capabilities"))
    frank = _dict(_dict(caps.get("experimental")).get("frank"))
    return {
        "protocolVersion": result.get("protocolVersion"),
        "frank": ext_caps(frank),
        "tools": "tools" in caps,
    }


def tool_projection(tool):
    tool = _dict(tool)
    schema = _dict(tool.get("inputSchema"))
    return {
        "name": tool.get("name"),
        "description": tool.get("description"),
        "properties": sorted(_dict(schema.get("properties"))),
        "required": sorted(schema.get("required") or []),
    }


def tools_projection(result):
    tools = _dict(result).get("tools")
    if not isinstance(tools, list):
        return normalize(result)
    return {"tools": [tool_projection(tool) for tool in tools]}


def framing(msg):
    """The JSON-RPC members a projection keeps so that jsonrpc and id are compared (rule 1)."""
    return {key: msg[key] for key in ("jsonrpc", "id") if key in msg}


def project(msg, method):
    """The part of one message the compare rules look at."""
    if not isinstance(msg, dict):
        return msg
    if "error" in msg:
        error = _dict(msg["error"])
        return {**framing(msg), "error": {"code": error.get("code"), "message": error.get("message")}}
    if "result" in msg and method == "initialize":
        return {**framing(msg), "result": init_projection(msg["result"])}
    if "result" in msg and method == "tools/list":
        return {**framing(msg), "result": tools_projection(msg["result"])}
    if msg.get("method") == "frank/event":
        event = _dict(_dict(msg.get("params")).get("event"))
        if event.get("type") == "agent_end":
            roles = [_dict(item).get("role") for item in event.get("messages") or []]
            return {"method": "frank/event", "event": {"type": "agent_end"}, "roles": roles}
    return normalize(msg)

def without_session(msg):
    """A frank/tools/call minus params.sessionId, which session_bound checks on its own."""
    params = _dict(_dict(msg).get("params"))
    if _dict(msg).get("method") != "frank/tools/call" or "sessionId" not in params:
        return msg
    return {**msg, "params": {key: value for key, value in params.items() if key != "sessionId"}}


class Kernel:
    def __init__(self, python, runner, deadline):
        self.deadline = deadline
        self.proc = subprocess.Popen(
            [python, "-u", runner, "--cell-timeout-secs", CELL_TIMEOUT_SECS],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        )
        self.inbox = queue.Queue()
        self.unread = collections.deque()
        self.methods = {}
        self.stderr = bytearray()
        threading.Thread(target=self._pump_stdout, daemon=True).start()
        self._err_thread = threading.Thread(target=self._pump_stderr, daemon=True)
        self._err_thread.start()

    def _pump_stdout(self):
        for raw in self.proc.stdout:
            self.inbox.put(parse_line(raw))
        self.inbox.put(EOF)

    def _pump_stderr(self):
        for raw in self.proc.stderr:
            self.stderr.extend(raw)

    def send(self, message):
        if isinstance(message, dict) and "id" in message and "method" in message:
            self.methods[_key(message["id"])] = message["method"]
        self.proc.stdin.write((json.dumps(message, separators=(",", ":")) + "\n").encode("utf-8"))
        self.proc.stdin.flush()

    def close_stdin(self):
        self.proc.stdin.close()

    def take(self):
        """Next message, EOF, or TIMEOUT; no exception."""
        if self.unread:
            return self.unread.popleft()
        try:
            return self.inbox.get(timeout=self.deadline)
        except queue.Empty:
            return TIMEOUT

    def recv(self, what):
        msg = self.take()
        if msg is TIMEOUT:
            raise Abort(f"{what}: no message from the kernel within {self.deadline:g} s")
        if msg is EOF:
            raise Abort(f"{what}: the kernel closed its stdout")
        return msg

    def await_reply(self, rid, what):
        while True:
            msg = self.recv(what)
            if isinstance(msg, dict) and msg.get("id") == rid and ("result" in msg or "error" in msg):
                return msg

    def shutdown(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=self.deadline)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self._err_thread.join(timeout=1)


class Replay:
    def __init__(self, kernel):
        self.kernel = kernel
        self.failures = 0
        self.matched = 0
        # frank/toolCallId -> frank/sessionId of each tools/call the harness wrote (contract 2.5).
        self.served = {}
        # One token per run, written into every tools/call (contract 2.5): a kernel that prints a constant session id cannot match it.
        self.session = uuid.uuid4().hex

    def run(self, entries):
        i = 0
        while i < len(entries):
            number, kind, body = entries[i]
            if kind == "H>":
                self.write(number, body)
                i += 1
            elif kind == "H!":
                self.kernel.close_stdin()
                i += 1
            elif kind == "E!":
                self.exit_status(number, body)
                i += 1
            elif _is_frank_output(body):
                end = self.output_run_end(entries, i)
                self.output_run(entries[i:end])
                i = end
            else:
                self.line(number, body)
                i += 1

    def output_run_end(self, entries, start):
        """Consecutive E> frank/output lines that share a callId form one run (rule 12)."""
        call_id = _dict(entries[start][2].get("params")).get("callId")
        end = start
        while end < len(entries) and entries[end][1] == "E>" and is_output(entries[end][2], call_id):
            end += 1
        return end

    def write(self, number, body):
        if _dict(body).get("method") == "tools/call":
            meta = _dict(_dict(body).get("params")).get("_meta")
            if "frank/toolCallId" in _dict(meta) and "frank/sessionId" in _dict(meta):
                meta = {**meta, "frank/sessionId": self.session}
                body = {**body, "params": {**body["params"], "_meta": meta}}
                self.served[meta["frank/toolCallId"]] = self.session
        try:
            self.kernel.send(body)
        except (OSError, ValueError) as exc:
            raise Abort(f"line {number}: could not write to the kernel: {exc}")

    def line(self, number, expected):
        received = self.kernel.recv(f"line {number}")
        method = self.kernel.methods.get(_key(_dict(expected).get("id")))
        same = _key(project(without_session(expected), method)) == _key(project(without_session(received), method))
        if same and _dict(expected).get("method") == "frank/tools/call" and not self.session_bound(expected, received):
            self.session_mismatch(number, expected, received)
        elif same:
            self.matched += 1
        else:
            self.mismatch(number, expected, received)

    def session_bound(self, expected, received):
        """A nested call must carry the frank/sessionId of the tools/call it serves (contract 2.5)."""
        parent = _dict(_dict(expected).get("params")).get("parentToolCallId")
        if parent not in self.served:
            return False
        params = _dict(_dict(received).get("params"))
        return "sessionId" in params and _key(params["sessionId"]) == _key(self.served[parent])

    def session_mismatch(self, number, expected, received):
        """Name both session ids: a wrong kernel and a constant one print identical lines otherwise."""
        self.failures += 1
        parent = _dict(_dict(expected).get("params")).get("parentToolCallId")
        params = _dict(_dict(received).get("params"))
        answered = dumps(params["sessionId"]) if "sessionId" in params else "missing"
        print(f"line {number} mismatch: sessionId is not the one the harness sent for parentToolCallId {dumps(parent)}")
        print(f"  harness sent frank/sessionId: {dumps(self.served.get(parent))}")
        print(f"  kernel sent sessionId: {answered}")
        print(f"  fixture line: {dumps(expected)}")

    def output_run(self, run):
        number = run[0][0]
        call_id = _dict(run[0][2].get("params")).get("callId")
        expected = "".join(_output_text(body) for _, _, body in run)
        first = self.kernel.recv(f"line {number}")
        if not is_output(first, call_id):
            self.mismatch(number, output_message(call_id, expected), first)
            return
        chunks = [first]
        while True:
            nxt = self.kernel.take()
            if nxt is TIMEOUT:
                break
            if is_output(nxt, call_id):
                chunks.append(nxt)
                continue
            self.kernel.unread.appendleft(nxt)
            break
        shape = _key(output_shape(output_message(call_id, "")))
        odd = next((chunk for chunk in chunks if _key(output_shape(chunk)) != shape), None)
        text = "".join(_output_text(chunk) for chunk in chunks)
        if odd is not None:
            self.mismatch(number, output_message(call_id, expected), odd)
        elif text == expected:
            self.matched += len(run)
        else:
            self.mismatch(number, output_message(call_id, expected), output_message(call_id, text))

    def exit_status(self, number, expected):
        try:
            code = self.kernel.proc.wait(timeout=self.kernel.deadline)
        except subprocess.TimeoutExpired:
            raise Abort(f"line {number}: the kernel did not exit within {self.kernel.deadline:g} s")
        if code != expected:
            self.mismatch(number, {"exit": expected}, {"exit": code})
        self.drain(number)

    def drain(self, number):
        """Once the child has exited, only end of stream may follow the last line (rule 9)."""
        while True:
            msg = self.kernel.take()
            if msg is EOF:
                return
            if msg is TIMEOUT:
                raise Abort(f"line {number}: the kernel's stdout did not close after it exited")
            self.mismatch(number, {"stream": "end"}, msg)

    def mismatch(self, number, expected, received):
        self.failures += 1
        print(f"line {number} mismatch:")
        print(f"  expected: {dumps(expected)}")
        print(f"  received: {dumps(received)}")

    def abort(self, message):
        self.failures += 1
        print(message)


def fresh_kernel_check(python, runner, deadline):
    """A restarted kernel must have an empty namespace. Return None on success, else a message."""
    try:
        kernel = Kernel(python, runner, deadline)
    except OSError as exc:
        return f"fresh kernel: could not start the runner: {exc}"
    try:
        kernel.send(INIT_REQUEST)
        init = kernel.await_reply(1, "fresh kernel initialize")
        if "result" not in init:
            return f"fresh kernel: initialize failed: {dumps(init)}"
        kernel.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        kernel.send(
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "python", "arguments": {"code": "print(x)"}},
            }
        )
        reply = kernel.await_reply(2, "fresh kernel cell")
    except Abort as exc:
        return f"fresh kernel: {exc}"
    finally:
        kernel.shutdown()
    result = _dict(reply.get("result"))
    text = "".join(
        block.get("text", "")
        for block in result.get("content") or []
        if isinstance(block, dict) and block.get("type") == "text"
    )
    if result.get("isError") is True and "NameError" in text:
        return None
    return f"fresh kernel: expected isError true with NameError, received {dumps(reply)}"


def main(argv=None):
    parser = argparse.ArgumentParser(description="Replay ext-wire-1 fixture B against the Python kernel.")
    parser.add_argument("--fixture", required=True)
    parser.add_argument("--runner", default=DEFAULT_RUNNER)
    parser.add_argument("--python", default=sys.executable)
    parser.add_argument("--deadline", type=float, default=10.0, help="seconds to wait for each kernel line")
    args = parser.parse_args(argv)

    if args.deadline <= 0:
        print("replay_fixture_b: --deadline must be positive", file=sys.stderr)
        return EXIT_USAGE

    fixture = os.path.abspath(args.fixture)
    if not os.path.isfile(fixture):
        print(f"replay_fixture_b: fixture not found: {fixture}", file=sys.stderr)
        return EXIT_USAGE
    try:
        total_lines, entries = parse_fixture(fixture)
    except (OSError, UnicodeDecodeError, FixtureError) as exc:
        print(f"replay_fixture_b: cannot read fixture: {exc}", file=sys.stderr)
        return EXIT_USAGE

    python = shutil.which(args.python)
    if python is None:
        print(f"replay_fixture_b: interpreter not found: {args.python}", file=sys.stderr)
        return EXIT_USAGE

    runner = os.path.abspath(args.runner)
    if not os.path.isfile(runner):
        print(f"replay_fixture_b: runner not found: {runner}", file=sys.stderr)
        return EXIT_NO_RUNNER

    try:
        kernel = Kernel(python, runner, args.deadline)
    except OSError as exc:
        print(f"replay_fixture_b: could not start the runner: {exc}", file=sys.stderr)
        return EXIT_USAGE

    replay = Replay(kernel)
    try:
        replay.run(entries)
    except Abort as exc:
        replay.abort(str(exc))
    finally:
        kernel.shutdown()

    if replay.failures == 0:
        problem = fresh_kernel_check(python, runner, args.deadline)
        if problem is None:
            print("fresh kernel: print(x) after a restart answered isError true with NameError")
        else:
            replay.failures += 1
            print(problem)

    extension_total = sum(1 for _, kind, _ in entries if kind == "E>")
    print(
        f"summary: fixture lines {total_lines}, extension lines matched "
        f"{replay.matched} of {extension_total}, failures {replay.failures}"
    )
    if replay.failures:
        tail = kernel.stderr.decode("utf-8", "replace")[-4000:]
        if tail:
            print("kernel stderr:", file=sys.stderr)
            print(tail, file=sys.stderr)
        return EXIT_FAIL
    return 0


if __name__ == "__main__":
    sys.exit(main())
