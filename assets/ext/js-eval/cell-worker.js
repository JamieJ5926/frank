import vm from "node:vm";
import util from "node:util";
import fs from "node:fs/promises";
import path from "node:path";

class ToolError extends Error {
  constructor(message) {
    super(message);
    this.name = "ToolError";
  }
}

class ConfigError extends Error {
  constructor(message) {
    super(message);
    this.name = "ConfigError";
  }
}

const pendingTools = new Map();
let toolSeq = 0;
const pendingConfig = new Map();
let configSeq = 0;
let currentRunId = null;

function formatArgs(args) {
  return args
    .map((arg) => (typeof arg === "string" ? arg : util.inspect(arg, { depth: 6, colors: false, breakLength: 120 })))
    .join(" ");
}

function emit(args) {
  postMessage({ type: "text", runId: currentRunId, chunk: formatArgs(args) + "\n" });
}

const consoleBridge = {
  log: (...args) => emit(args),
  error: (...args) => emit(args),
  warn: (...args) => emit(args),
};

// A rejection nobody awaited would end the worker and with it the namespace, so it reports as output instead.
process.on("unhandledRejection", (reason) => emit([reason]));

const frank = {
  ToolError,
  tool(name, args) {
    // The parent speaks JSON on the wire, so the round trip runs here, where a failure can reject the call.
    let wire;
    try {
      const json = JSON.stringify(args === undefined ? {} : args);
      wire = json === undefined ? undefined : JSON.parse(json);
    } catch (error) {
      return Promise.reject(new ContextTypeError(error.message));
    }
    return new Promise((resolve, reject) => {
      const toolId = String(++toolSeq);
      pendingTools.set(toolId, { resolve, reject });
      postMessage({ type: "tool", runId: currentRunId, toolId, name, arguments: wire });
    });
  },
  config: {
    schema(prefix) {
      return configCall("schema", { prefix });
    },
    get(prefix) {
      return configCall("get", { prefix });
    },
    set(changes, opts) {
      return configCall("set", { changes, opts });
    },
  },
};

function configCall(op, args) {
  let wire;
  try {
    const json = JSON.stringify(args === undefined ? {} : args);
    wire = json === undefined ? {} : JSON.parse(json);
  } catch (error) {
    return Promise.reject(new ConfigError(error.message));
  }
  return new Promise((resolve, reject) => {
    const requestId = `c${++configSeq}`;
    pendingConfig.set(requestId, { resolve, reject });
    postMessage({ type: "config", runId: currentRunId, requestId, op, args: wire });
  });
}

const resolvePath = (file) => path.resolve(process.cwd(), file);

function sliceLines(content, offset, limit) {
  const first = Number.isFinite(offset) ? Math.max(1, offset) : 1;
  if (!Number.isInteger(first)) throw new RangeError(`offset must be a line number, got ${offset}`);
  const start = first - 1;
  const lines = content.match(/[^\n]*\n|[^\n]+$/g) ?? [];
  return lines.slice(start, limit == null ? undefined : start + limit).join("");
}

async function read(file, { offset = 1, limit } = {}) {
  return sliceLines(await fs.readFile(resolvePath(file), "utf8"), offset, limit);
}

async function write(file, data) {
  const target = resolvePath(file);
  await fs.mkdir(path.dirname(target), { recursive: true });
  await Bun.write(target, data);
  return target;
}

function env(key, value) {
  if (key === undefined) return Object.fromEntries(Object.keys(process.env).sort().map((name) => [name, process.env[name]]));
  if (value !== undefined) {
    process.env[key] = String(value);
    return value;
  }
  return process.env[key];
}

async function output(...args) {
  const last = args.at(-1);
  const { offset, limit } = typeof last === "object" && last !== null ? args.pop() : {};
  if (args.length === 0) throw new Error("output needs at least one id");
  const contents = await Promise.all(args.map((id) => frank.tool("read", { path: id, offset, limit })));
  return args.length === 1 ? contents[0] : args.map((id, i) => ({ id, content: contents[i] }));
}

// The context lives as long as this worker: the parent replaces the whole worker to reset it,
// because V8 cannot interrupt a running cell from inside.
const context = vm.createContext({ console: consoleBridge, frank, read, write, env, output });
const ContextTypeError = vm.runInContext("TypeError", context);

// Bun ignores a negative vm columnOffset, so an await cell's wrapper prefix is taken off the line-1 columns of that cell's own frames.
function stackOf(error, file, prefix) {
  const stack = typeof error?.stack === "string" ? error.stack : String(error);
  if (prefix === 0) return stack;
  const frame = new RegExp(`^(\\s+at (?:.*[ (])?)${file.replaceAll(".", "\\.")}:1:(\\d+)(\\)?)$`, "gm");
  return stack.replace(frame, (_, head, column, tail) => `${head}${file}:1:${Number(column) - prefix}${tail}`);
}

const ASYNC_PREFIX = "(async () => {";
function compile(code, file) {
  try {
    return { script: new vm.Script(code, { filename: file }), isAsync: false };
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    try {
      return { script: new vm.Script(`${ASYNC_PREFIX}${code}\n})()`, { filename: file }), isAsync: true };
    } catch {
      throw error;
    }
  }
}

async function runCell(runId, code, timeoutMs) {
  currentRunId = runId;
  // A file name unique to this run confines the column fix to this cell's frames.
  const file = `cell-${runId}.js`;
  let result;
  let prefix = 0;
  try {
    const { script, isAsync } = compile(code, file);
    if (isAsync) prefix = ASYNC_PREFIX.length;
    let value;
    try {
      // The vm timeout ends a spinning cell from inside. Terminating this thread while it is in runInContext crashes Bun 1.3.
      value = script.runInContext(context, { timeout: timeoutMs });
    } finally {
      postMessage({ type: "syncEnd", runId });
    }
    if (isAsync) value = await value;
    result = { type: "result", runId, ok: true, value: value === undefined ? null : String(value) };
  } catch (error) {
    const timedOut = error?.code === "ERR_SCRIPT_EXECUTION_TIMEOUT";
    result = { type: "result", runId, ok: false, timedOut, error: stackOf(error, file, prefix) };
  }
  // Unhandled rejections surface after the microtasks drain; wait a turn so one from this cell prints before its result.
  await new Promise((resolve) => setTimeout(resolve, 0));
  postMessage(result);
}

function settleTool({ toolId, text, isError }) {
  const pending = pendingTools.get(toolId);
  if (!pending) return;
  pendingTools.delete(toolId);
  if (isError) pending.reject(new ToolError(text));
  else pending.resolve(text);
}

function settleConfig({ requestId, result, error }) {
  const pending = pendingConfig.get(requestId);
  if (!pending) return;
  pendingConfig.delete(requestId);
  if (error != null) {
    const message = typeof error === "string" ? error : String(error?.message ?? error);
    pending.reject(new ConfigError(message));
  } else {
    pending.resolve(result);
  }
}

self.onmessage = ({ data }) => {
  if (data.type === "run") runCell(data.runId, data.code, Math.max(1, data.deadline - Date.now()));
  else if (data.type === "toolResult") settleTool(data);
  else if (data.type === "configResult") settleConfig(data);
};

postMessage({ type: "ready" });
