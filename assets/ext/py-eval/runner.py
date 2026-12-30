"""Python kernel for the frank extension protocol, ext-wire-1.

One JSON-RPC message per line on stdin and stdout. Cells run one at a time on
the main thread in one namespace. A reader thread takes the wire, so cancels
and host answers arrive while a cell runs.
"""

import ast
import base64
import builtins
import collections
import io
import json
import math
import os
import signal
import sys
import threading

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import frank

DEFAULT_CELL_TIMEOUT_SECS = 30
# The host always passes loop.maxParallelToolCalls; this matches its default for a bare run.
DEFAULT_MAX_PARALLEL_TOOL_CALLS = 10
FLUSH_INTERVAL_SECS = 0.05
IMAGE_MIMES = ("image/png", "image/jpeg")
CANCELLED_RESULT = {"content": [{"type": "text", "text": "cell cancelled"}], "isError": True}
DEFERRED = object()

TOOL = json.loads(r'''{"name":"python","description":"Runs Python in the session kernel. Cells have display, read, write, env and output builtins, and frank.tool calls host tools","inputSchema":{"type":"object","properties":{"code":{"type":"string","description":"Python source to run in the session kernel"},"timeoutSecs":{"type":"number","exclusiveMinimum":0,"description":"Seconds before the cell is interrupted"},"reset":{"type":"boolean","description":"Clear the kernel namespace before running"}},"required":["code"],"additionalProperties":false}}''')
TOOL_ARGUMENTS = frozenset(TOOL["inputSchema"]["properties"])


class RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code
        self.message = message


class _Reply:
    def __init__(self):
        self.event = threading.Event()
        self.result = None
        self.error = None


class _Cell:
    def __init__(self, req_id, code, timeout, reset, session_id, tool_call_id):
        self.id = req_id
        self.code = code
        self.timeout = timeout
        self.reset = reset
        self.session_id = session_id
        self.tool_call_id = tool_call_id
        self.reason = None
        self.armed = False
        self.output = []
        self.pending = []
        self.host_calls = {}
        self.images = []
        self.flush_timer = None


def write_stderr(text):
    os.write(2, text.encode("utf-8", "backslashreplace"))


def _parse_cell(req_id, params, default_timeout):
    if not isinstance(params, dict):
        raise RpcError(-32602, "tools/call params must be an object")
    if params.get("name") != TOOL["name"]:
        raise RpcError(-32602, f"unknown tool: {params.get('name')!r}")
    args = params.get("arguments")
    if not isinstance(args, dict):
        raise RpcError(-32602, "arguments must be an object")
    unknown = sorted(set(args) - TOOL_ARGUMENTS)
    if unknown:
        raise RpcError(-32602, f"unknown argument(s): {', '.join(unknown)}")
    code = args.get("code")
    if not isinstance(code, str):
        raise RpcError(-32602, "arguments.code must be a string")
    timeout = default_timeout
    if "timeoutSecs" in args:
        timeout = args["timeoutSecs"]
        valid = (
            isinstance(timeout, (int, float))
            and not isinstance(timeout, bool)
            and timeout > 0
            and (not isinstance(timeout, float) or math.isfinite(timeout))
        )
        if not valid:
            raise RpcError(-32602, "arguments.timeoutSecs must be a positive number")
    reset = args.get("reset", False)
    if not isinstance(reset, bool):
        raise RpcError(-32602, "arguments.reset must be a boolean")
    meta = params.get("_meta")
    if not isinstance(meta, dict):
        meta = {}
    return _Cell(req_id, code, timeout, reset, meta.get("frank/sessionId"), meta.get("frank/toolCallId"))


def _secs_text(secs):
    value = float(secs)
    return str(int(value)) if value.is_integer() else repr(value)


def _error_result(text):
    return {"content": [{"type": "text", "text": text}], "isError": True}


def _traceback_text(error):
    import traceback

    formatted = traceback.TracebackException.from_exception(error)
    formatted.stack = traceback.StackSummary.from_list(
        [frame for frame in formatted.stack if frame.filename != __file__]
    )
    return "".join(formatted.format())


def _safe_repr(value):
    try:
        return repr(value)
    except Exception:
        return f"<unrepr {type(value).__name__}>"


def _base64(data):
    if isinstance(data, str):
        return data
    if not isinstance(data, (bytes, bytearray)):
        data = repr(data).encode("utf-8")
    return base64.b64encode(bytes(data)).decode("ascii")


def _matplotlib_png(value):
    figure = sys.modules.get("matplotlib.figure")
    if figure is None or not isinstance(value, figure.Figure):
        return None
    buf = io.BytesIO()
    try:
        value.savefig(buf, format="png", bbox_inches="tight")
    except Exception:
        return None
    return buf.getvalue()


def _image_bundle(value):
    bundle = {}
    png = _matplotlib_png(value)
    if png is not None:
        bundle["image/png"] = png
    mimebundle = getattr(value, "_repr_mimebundle_", None)
    if callable(mimebundle):
        try:
            data = mimebundle()
        except Exception:
            data = None
        if isinstance(data, tuple):
            data = data[0] if data else None
        if isinstance(data, dict):
            bundle.update({str(k): v for k, v in data.items() if v is not None})
    for attr, mime in (("_repr_png_", "image/png"), ("_repr_jpeg_", "image/jpeg")):
        if mime in bundle:
            continue
        method = getattr(value, attr, None)
        if not callable(method):
            continue
        try:
            data = method()
        except Exception:
            continue
        if data is not None:
            bundle[mime] = data
    return bundle


def _image_block(value):
    bundle = _image_bundle(value)
    for mime in IMAGE_MIMES:
        if mime in bundle:
            return {"type": "image", "data": _base64(bundle[mime]), "mimeType": mime}
    return None


class _Stream(io.TextIOBase):
    encoding = "utf-8"

    def __init__(self, kernel):
        super().__init__()
        self._kernel = kernel

    def writable(self):
        return True

    def write(self, data):
        text = data if isinstance(data, str) else str(data)
        self._kernel.emit(text)
        return len(text)


class Kernel:
    def __init__(self, cell_timeout, wire_in, wire_out):
        self.cell_timeout = cell_timeout
        self.wire_in = wire_in
        self.wire_out = wire_out
        self.cell_thread = threading.get_ident()
        self.namespace = {"__name__": "__main__"}
        self.lock = threading.RLock()
        self.wakeup = threading.Condition(self.lock)
        self.waiting = collections.deque()
        self.running = None
        self.closing = False
        self.pending = {}
        self.counter = 0

    def _send(self, message):
        line = json.dumps(message, separators=(",", ":")).encode("ascii") + b"\n"
        with self.lock:
            self.wire_out.write(line)
            self.wire_out.flush()

    def reply(self, req_id, result):
        self._send({"jsonrpc": "2.0", "id": req_id, "result": result})

    def reply_error(self, req_id, code, message):
        self._send({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})

    def read_wire(self):
        for raw in self.wire_in:
            if not raw.strip():
                continue
            try:
                msg = json.loads(raw)
            except ValueError as exc:
                self.reply_error(None, -32700, str(exc))
                continue
            self.dispatch(msg)
        self.on_eof()

    def dispatch(self, msg):
        if not isinstance(msg, dict) or ("method" in msg and not isinstance(msg["method"], str)):
            self.reply_error(None, -32600, "invalid request")
            return
        method = msg.get("method")
        if method is None:
            self.accept_response(msg)
            return
        if "id" not in msg:
            handler = NOTIFICATIONS.get(method)
            if handler is not None:
                handler(self, None, msg.get("params"))
            return
        handler = REQUESTS.get(method)
        if handler is None:
            self.reply_error(msg["id"], -32601, f"method not found: {method}")
            return
        try:
            result = handler(self, msg["id"], msg.get("params"))
        except RpcError as exc:
            self.reply_error(msg["id"], exc.code, exc.message)
            return
        if result is not DEFERRED:
            self.reply(msg["id"], result)

    def accept_response(self, msg):
        rid = msg.get("id")
        with self.lock:
            reply = self.pending.pop(rid, None) if isinstance(rid, str) else None
        if reply is None:
            write_stderr(f"python kernel: dropped response with no pending call, id {rid!r}\n")
            return
        if "error" in msg:
            reply.error = msg["error"]
        else:
            reply.result = msg.get("result")
        reply.event.set()

    def initialize(self, _req_id, params):
        offered = params.get("protocolVersion") if isinstance(params, dict) else None
        if not isinstance(offered, str):
            raise RpcError(-32602, "initialize needs params.protocolVersion as a string")
        return {
            "protocolVersion": offered,
            "capabilities": {"tools": {}, "experimental": {"frank": {"protocol": 1}}},
            "serverInfo": {"name": "python", "version": "1"},
        }

    def tools_list(self, _req_id, _params):
        return {"tools": [TOOL]}

    def ping(self, _req_id, _params):
        return {}

    def tools_call(self, req_id, params):
        cell = _parse_cell(req_id, params, self.cell_timeout)
        with self.lock:
            self.waiting.append(cell)
            self.wakeup.notify_all()
        return DEFERRED

    def initialized(self, _req_id, _params):
        return None

    def cancelled(self, _req_id, params):
        req_id = params.get("requestId") if isinstance(params, dict) else None
        with self.lock:
            if self.running is not None and self.running.id == req_id:
                self._interrupt(self.running, "cancel")
                return
            for cell in self.waiting:
                if cell.id == req_id and cell.reason is None:
                    cell.reason = "cancel"

    def _interrupt(self, cell, reason):
        if cell is not self.running or cell.reason is not None:
            return
        cell.reason = reason
        if cell.armed:
            signal.pthread_kill(self.cell_thread, signal.SIGINT)

    def _on_timeout(self, cell):
        with self.lock:
            self._interrupt(cell, "timeout")

    def on_eof(self):
        with self.lock:
            self.closing = True
            self.waiting.clear()
            if self.running is not None:
                self._interrupt(self.running, "cancel")
            self.wakeup.notify_all()

    def serve_cells(self):
        while True:
            with self.lock:
                while not self.waiting and not self.closing:
                    self.wakeup.wait()
                if not self.waiting:
                    return
                cell = self.waiting.popleft()
                self.running = cell
            self._run(cell)
            # The wait above may last as long as the agent does; holding the cell keeps its output and images.
            del cell

    def _run(self, cell):
        error = None
        result = None
        timer = None
        try:
            with self.lock:
                signal.signal(signal.SIGINT, signal.default_int_handler)
                cell.armed = True
            if cell.reason is not None:
                raise KeyboardInterrupt
            if cell.reset:
                self.namespace.clear()
                self.namespace["__name__"] = "__main__"
            timer = threading.Timer(cell.timeout, self._on_timeout, (cell,))
            timer.daemon = True
            timer.start()
            result = self._exec(cell)
        except BaseException as exc:
            error = exc
        self._disarm()
        if timer is not None:
            timer.cancel()
        with self.lock:
            self.running = None
            self._cancel_calls(cell)
        if error is not None:
            result = self._failure(cell, error)
            # The traceback holds this frame, so keeping the exception here makes a cycle
            # that keeps the failed cell's locals alive until the next cyclic collection.
            error = None
        self._flush(cell)
        self.reply(cell.id, result)

    def _disarm(self):
        # A signal sent just before this point may still be pending. Retry
        # until SIG_IGN is installed, so no interrupt can land after the cell.
        while True:
            try:
                signal.signal(signal.SIGINT, signal.SIG_IGN)
                return
            except KeyboardInterrupt:
                pass

    def _failure(self, cell, error):
        if isinstance(error, KeyboardInterrupt) and cell.reason is not None:
            if cell.reason == "timeout":
                output = "".join(cell.output)
                if output and not output.endswith("\n"):
                    output += "\n"
                return _error_result(f"{output}cell timed out after {_secs_text(cell.timeout)} s; variables are kept")
            return CANCELLED_RESULT
        return _error_result("".join(cell.output) + _traceback_text(error))

    def _exec(self, cell):
        tree = compile(cell.code, "<cell>", "exec", ast.PyCF_ONLY_AST)
        tail = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            tail = compile(ast.Expression(body=tree.body.pop().value), "<cell>", "eval")
        exec(compile(tree, "<cell>", "exec"), self.namespace)
        if tail is not None:
            value = eval(tail, self.namespace)
            if value is not None:
                self.emit(_safe_repr(value) + "\n")
                image = _image_block(value)
                if image is not None:
                    cell.images.append(image)
        return {
            "content": [{"type": "text", "text": "".join(cell.output)}, *cell.images],
            "isError": False,
        }

    def emit(self, text):
        if not text:
            return
        with self.lock:
            cell = self.running
            if cell is None:
                write_stderr(text)
                return
            cell.output.append(text)
            cell.pending.append(text)
            if cell.flush_timer is None:
                cell.flush_timer = threading.Timer(FLUSH_INTERVAL_SECS, self._flush, (cell,))
                cell.flush_timer.daemon = True
                cell.flush_timer.start()

    def _flush(self, cell):
        with self.lock:
            cell.flush_timer = None
            if not cell.pending:
                return
            text = "".join(cell.pending)
            cell.pending.clear()
            self._send({"jsonrpc": "2.0", "method": "frank/output", "params": {"callId": cell.id, "text": text}})

    def display(self, value):
        image = _image_block(value)
        if image is None:
            return
        with self.lock:
            if self.running is not None:
                self.running.images.append(image)

    def host_call(self, name, arguments):
        return self._host_request("frank/tools/call", {"name": name, "arguments": arguments})

    def host_concurrency(self, calls):
        return self._host_request("frank/tools/concurrency", {"calls": calls})

    def _host_request(self, method, fields):
        with self.lock:
            cell = self.running
            if cell is None:
                raise frank.ToolError(frank.NOT_IN_CELL)
            if cell.session_id is None:
                raise frank.ToolError("frank.tool needs the host session id, and this cell started without one")
            self.counter += 1
            rid = f"e{self.counter}"
            reply = _Reply()
            self.pending[rid] = reply
            cell.host_calls[rid] = None
        params = {"sessionId": cell.session_id, **fields}
        if cell.tool_call_id is not None:
            params["parentToolCallId"] = cell.tool_call_id
        try:
            self._send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        except BaseException:
            self._forget(cell, rid)
            raise
        # A batch thread waits on its reply. It polls the cell's reason so a timeout or cancel ends the
        # wait: the cell thread joins the batch threads before _run can cancel their calls.
        while not reply.event.wait(0.05):
            if cell.reason is not None:
                self._abandon(cell, rid)
                raise frank.ToolError("cell cancelled")
        self._forget(cell, rid)
        if reply.error is not None:
            raise frank.ToolError(str(reply.error.get("message", "")))
        if not isinstance(reply.result, dict):
            raise frank.ToolError(f"host answered {method} without a result")
        return reply.result

    def _forget(self, cell, rid):
        with self.lock:
            self.pending.pop(rid, None)
            cell.host_calls.pop(rid, None)

    def _abandon(self, cell, rid):
        with self.lock:
            self.pending.pop(rid, None)
            cell.host_calls.pop(rid, None)
            self._send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": rid, "reason": "Cancelled"}})

    def _cancel_calls(self, cell):
        for rid in list(cell.host_calls):
            if self.pending.pop(rid, None) is None or cell.reason not in ("cancel", "timeout"):
                continue
            self._send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": rid, "reason": "Cancelled"}})
        cell.host_calls.clear()


REQUESTS = {
    "initialize": Kernel.initialize,
    "tools/list": Kernel.tools_list,
    "tools/call": Kernel.tools_call,
    "ping": Kernel.ping,
}

NOTIFICATIONS = {
    "notifications/initialized": Kernel.initialized,
    "notifications/cancelled": Kernel.cancelled,
}


def parse_args(argv):
    values = {
        "--cell-timeout-secs": DEFAULT_CELL_TIMEOUT_SECS,
        "--max-parallel-tool-calls": DEFAULT_MAX_PARALLEL_TOOL_CALLS,
    }
    args = iter(argv)
    for arg in args:
        flag, has_value, value = arg.partition("=")
        if flag not in values:
            usage_error(f"unknown argument: {arg}")
        if not has_value:
            value = next(args, "")
        try:
            number = int(value)
        except ValueError:
            usage_error(f"{flag} needs an integer, got {value!r}")
        if number < 1:
            usage_error(f"{flag} must be at least 1")
        values[flag] = number
    return values["--cell-timeout-secs"], values["--max-parallel-tool-calls"]


def usage_error(message):
    write_stderr(f"python kernel: {message}\n")
    sys.exit(2)


def take_wire():
    # Repoint fds 0 and 1 so cell reads of stdin and writes to stdout cannot touch the wire.
    wire_in = os.fdopen(os.dup(0), "rb")
    devnull = os.open(os.devnull, os.O_RDONLY)
    os.dup2(devnull, 0)
    os.close(devnull)
    wire_out = os.fdopen(os.dup(1), "wb")
    os.dup2(2, 1)
    return wire_in, wire_out


def main(argv):
    timeout, max_parallel = parse_args(argv)
    wire_in, wire_out = take_wire()
    kernel = Kernel(timeout, wire_in, wire_out)
    frank._max_parallel = max_parallel
    builtins.display = kernel.display
    builtins.read = frank.read
    builtins.write = frank.write
    builtins.env = frank.env
    builtins.output = frank.output
    sys.stdout = _Stream(kernel)
    sys.stderr = _Stream(kernel)
    frank._bridge = kernel.host_call
    frank._concurrency = kernel.host_concurrency
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    threading.Thread(target=kernel.read_wire, daemon=True).start()
    kernel.serve_cells()
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except OSError as exc:
        write_stderr(f"python kernel: startup failed: {exc}\n")
        sys.exit(1)
