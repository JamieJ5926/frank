"""Python tools for the frank extension protocol, ext-wire-1.

Each `<name>.py` in `--tools-dir` that defines a top-level function `<name>` is one tool. The
wire, the cell loop, the timeout and the cancel are the py-eval kernel's (`../py-eval/runner.py`),
loaded from its file here; this file only lists the tools and calls them.
"""

import ast
import asyncio
import importlib.util
import inspect
import json
import os
import re
import sys

_KERNEL_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "py-eval", "runner.py")
_spec = importlib.util.spec_from_file_location("frank_py_eval_runner", _KERNEL_PATH)
base = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(base)
_KernelBase = base.Kernel

TOOLS_DIR = None
SERVER_NAME = "python-tools"
IDENTIFIER = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
SIMPLE_TYPES = {"str": "string", "int": "integer", "float": "number", "bool": "boolean", "list": "array", "dict": "object"}


class Tool:
    def __init__(self, name, path, spec, params, required):
        self.name = name
        self.path = path
        self.spec = spec
        self.params = params
        self.required = required


def _base_name(node):
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return node.attr
    return None


def _is_none(node):
    return isinstance(node, ast.Constant) and node.value is None


def _nullable(schema):
    if not schema:
        return {}
    return {"anyOf": [schema, {"type": "null"}]}


def _literal_schema(node):
    elements = node.elts if isinstance(node, ast.Tuple) else [node]
    values = []
    for element in elements:
        if not isinstance(element, ast.Constant):
            return {}
        values.append(element.value)
    return {"enum": values}


def _annotation_schema(node):
    if node is None or _is_none(node):
        return {}
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.BitOr):
        if _is_none(node.right):
            return _nullable(_annotation_schema(node.left))
        if _is_none(node.left):
            return _nullable(_annotation_schema(node.right))
        return {}
    if isinstance(node, ast.Name) and node.id in SIMPLE_TYPES:
        return {"type": SIMPLE_TYPES[node.id]}
    if isinstance(node, ast.Subscript):
        head = _base_name(node.value)
        if head == "Optional":
            return _nullable(_annotation_schema(node.slice))
        if head == "Literal":
            return _literal_schema(node.slice)
        if isinstance(node.value, ast.Name) and head == "list":
            return {"type": "array", "items": _annotation_schema(node.slice)}
        if isinstance(node.value, ast.Name) and head == "dict":
            return {"type": "object"}
    return {}


def _docstring_line(node):
    doc = ast.get_docstring(node) or ""
    return next((line.strip() for line in doc.splitlines() if line.strip()), "")


def _function_tool(stem, path, tree):
    """The Tool for `path`, or the reason it is skipped as a string."""
    node = next(
        (
            item
            for item in tree.body
            if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)) and item.name == stem
        ),
        None,
    )
    if node is None:
        return "defines no top-level function " + stem
    args = node.args
    if args.posonlyargs:
        return "takes positional-only parameters"
    if args.vararg is not None:
        return "takes *args"
    if args.kwarg is not None:
        return "takes **kwargs"
    positional = args.args
    first_default = len(positional) - len(args.defaults)
    params = [(arg, index < first_default) for index, arg in enumerate(positional)]
    params += [(arg, default is None) for arg, default in zip(args.kwonlyargs, args.kw_defaults)]
    properties = {}
    required = []
    for arg, is_required in params:
        properties[arg.arg] = _annotation_schema(arg.annotation)
        if is_required:
            required.append(arg.arg)
    schema = {"type": "object", "properties": properties, "additionalProperties": False}
    if required:
        schema["required"] = required
    description = _docstring_line(node) or f"Python tool defined in {os.path.basename(path)}."
    spec = {"name": stem, "description": description, "inputSchema": schema}
    return Tool(stem, path, spec, set(properties), tuple(required))


def scan_tools(tools_dir):
    """The tools in `tools_dir`, keyed by name, read with ast only. Nothing is imported."""
    tools = {}
    for filename in sorted(os.listdir(tools_dir)):
        stem, dot, ext = filename.rpartition(".")
        if not dot or ext != "py" or not IDENTIFIER.fullmatch(stem):
            continue
        path = os.path.join(tools_dir, filename)
        if not os.path.isfile(path):
            continue
        try:
            with open(path, encoding="utf-8") as handle:
                text = handle.read()
        except (OSError, UnicodeDecodeError) as exc:
            base.write_stderr(f"python-tools: skipped {filename}: {exc}\n")
            continue
        lines = text.splitlines()
        if not any(line.startswith((f"def {stem}(", f"async def {stem}(")) for line in lines):
            continue
        try:
            tree = ast.parse(text, filename)
        except SyntaxError as exc:
            base.write_stderr(f"python-tools: skipped {filename}: syntax error on line {exc.lineno}\n")
            continue
        found = _function_tool(stem, path, tree)
        if isinstance(found, str):
            base.write_stderr(f"python-tools: skipped {filename}: {found}\n")
            continue
        tools[stem] = found
    return tools


class ToolKernel(_KernelBase):
    def __init__(self, cell_timeout, wire_in, wire_out):
        super().__init__(cell_timeout, wire_in, wire_out)
        self.tools = scan_tools(TOOLS_DIR)
        self.modules = {}

    def initialize(self, req_id, params):
        result = _KernelBase.initialize(self, req_id, params)
        result["serverInfo"] = {"name": SERVER_NAME, "version": "1"}
        return result

    def tools_list(self, _req_id, _params):
        return {"tools": [tool.spec for tool in self.tools.values()]}

    def tools_call(self, req_id, params):
        if not isinstance(params, dict):
            raise base.RpcError(-32602, "tools/call params must be an object")
        name = params.get("name")
        tool = self.tools.get(name) if isinstance(name, str) else None
        if tool is None:
            raise base.RpcError(-32602, f"unknown tool: {name!r}")
        args = params.get("arguments")
        if not isinstance(args, dict):
            raise base.RpcError(-32602, "arguments must be an object")
        unknown = sorted(set(args) - tool.params)
        if unknown:
            raise base.RpcError(-32602, f"unknown argument(s): {', '.join(unknown)}")
        missing = [arg for arg in tool.required if arg not in args]
        if missing:
            raise base.RpcError(-32602, f"missing argument(s): {', '.join(missing)}")
        meta = params.get("_meta")
        if not isinstance(meta, dict):
            meta = {}
        cell = base._Cell(
            req_id, None, self.cell_timeout, False, meta.get("frank/sessionId"), meta.get("frank/toolCallId")
        )
        cell.tool = tool
        cell.arguments = args
        with self.lock:
            self.waiting.append(cell)
            self.wakeup.notify_all()
        return base.DEFERRED

    def _function(self, tool):
        module = self.modules.get(tool.name)
        if module is None:
            spec = importlib.util.spec_from_file_location(f"frank_tool_{tool.name}", tool.path)
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
            self.modules[tool.name] = module
        return getattr(module, tool.name)

    def _exec(self, cell):
        function = self._function(cell.tool)
        if inspect.iscoroutinefunction(function):
            value = asyncio.run(function(**cell.arguments))
        else:
            value = function(**cell.arguments)
        output = "".join(cell.output)
        if value is None:
            text = ""
        elif isinstance(value, str):
            text = value
        else:
            text = json.dumps(value, ensure_ascii=False, default=str)
        if output and text and not output.endswith("\n"):
            output += "\n"
        return {"content": [{"type": "text", "text": output + text}], "isError": False}


base.REQUESTS.update(
    {
        "initialize": ToolKernel.initialize,
        "tools/list": ToolKernel.tools_list,
        "tools/call": ToolKernel.tools_call,
    }
)


def take_tools_dir(argv):
    rest = []
    tools_dir = None
    args = iter(argv)
    for arg in args:
        flag, has_value, value = arg.partition("=")
        if flag != "--tools-dir":
            rest.append(arg)
            continue
        if not has_value:
            value = next(args, "")
        tools_dir = value
    if not tools_dir:
        base.usage_error("--tools-dir needs a folder")
    return tools_dir, rest


def main(argv):
    global TOOLS_DIR
    TOOLS_DIR, rest = take_tools_dir(argv)
    sys.path.insert(0, TOOLS_DIR)
    # The kernel's own main builds `Kernel`, so this subclass takes its place for the run.
    base.Kernel = ToolKernel
    return base.main(rest)


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except OSError as exc:
        base.write_stderr(f"python-tools: startup failed: {exc}\n")
        sys.exit(1)
