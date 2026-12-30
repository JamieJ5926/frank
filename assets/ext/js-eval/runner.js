import readline from "node:readline";

const PROTOCOL_VERSION = "2025-11-25";
const CELL_WORKER = new URL("./cell-worker.js", import.meta.url);
const DEFAULT_CELL_TIMEOUT_SECS = 30;
const FLUSH_MS = 50;
// setTimeout runs a delay above this at 1 ms, so a longer cell timeout would fire at once.
const MAX_TIMER_MS = 2147483647;

class RpcError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

const invalid = (message) => new RpcError(-32602, message);
const noop = () => {};
const isObject = (value) => typeof value === "object" && value !== null && !Array.isArray(value);

function parseCellTimeout(argv) {
  let raw = DEFAULT_CELL_TIMEOUT_SECS;
  const prefix = "--cell-timeout-secs=";
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--cell-timeout-secs") {
      raw = argv[i + 1];
      i++;
    } else if (argv[i].startsWith(prefix)) {
      raw = argv[i].slice(prefix.length);
    }
  }
  const secs = Number(raw);
  if (!(Number.isFinite(secs) && secs > 0)) {
    process.stderr.write(`invalid --cell-timeout-secs: ${raw}\n`);
    process.exit(2);
  }
  return secs;
}

const cellTimeoutSecs = parseCellTimeout(process.argv.slice(2));

const TOOL = {
  name: "js",
  description:
    "Runs JavaScript in the session kernel. Globals: console.log, read(path, {offset, limit}), write(path, data), env(key, value), output(...ids, {offset, limit}); call host tools with await frank.tool(name, args); read and write settings with frank.config.schema(prefix), frank.config.get(prefix), frank.config.set(changes, opts)",
  inputSchema: {
    type: "object",
    properties: {
      code: { type: "string", description: "JavaScript source to run in the session kernel" },
      timeoutSecs: { type: "number", exclusiveMinimum: 0, description: "Seconds before the cell is interrupted" },
      reset: { type: "boolean", description: "Clear the kernel namespace before running" },
    },
    required: ["code"],
    additionalProperties: false,
  },
};

const kernel = { worker: null, run: null };
// Every call from accept to answer, so a cancel can find a call still queued behind the previous cell.
const runs = new Map();
let queue = Promise.resolve();
let sessionId = null;
let runSeq = 0;
let nestedSeq = 0;
// Host tool requests awaiting an answer, keyed by request id. They belong to the live worker and die with it.
const outstanding = new Map();

function send(message) {
  process.stdout.write(JSON.stringify(message) + "\n");
}

function okResult(text) {
  return { content: [{ type: "text", text }], isError: false };
}

function errorResult(text) {
  return { content: [{ type: "text", text }], isError: true };
}

function joinText(result) {
  const blocks = Array.isArray(result?.content) ? result.content : [];
  return blocks
    .filter((block) => block?.type === "text")
    .map((block) => block.text)
    .join("\n");
}

function startWorker() {
  const thread = new Worker(CELL_WORKER);
  const worker = { thread, ready: null, resolveReady: null, rejectReady: null };
  worker.ready = new Promise((resolve, reject) => {
    worker.resolveReady = resolve;
    worker.rejectReady = reject;
  });
  thread.onmessage = ({ data }) => {
    if (kernel.worker !== worker) return;
    if (data.type === "ready") worker.resolveReady();
    else onWorkerMessage(worker, data);
  };
  thread.onerror = (event) => {
    if (kernel.worker !== worker) return;
    const message = String(event.message ?? "cell worker failed");
    worker.rejectReady(new Error(message));
    const run = kernel.run;
    teardown();
    if (run) finish(run, errorResult(`${outputLines(run)}${message}\nthe kernel restarted and its variables are gone`));
  };
  kernel.worker = worker;
  return worker;
}

function terminateWorker() {
  if (!kernel.worker) return;
  kernel.worker.thread.terminate();
  kernel.worker = null;
  outstanding.clear();
}

function newRun(callId, meta) {
  const run = {
    id: ++runSeq,
    callId,
    sessionId,
    toolCallId: meta["frank/toolCallId"] ?? null,
    output: "",
    pending: "",
    done: false,
    flushTimer: null,
    cellTimer: null,
    secs: 0,
    deadline: 0,
    inSync: false,
    timeoutPending: false,
    finished: null,
    resolve: null,
  };
  run.finished = new Promise((resolve) => {
    run.resolve = resolve;
  });
  return run;
}

function appendOutput(run, text) {
  run.output += text;
  run.pending += text;
  run.flushTimer ??= setTimeout(() => flushPending(run), FLUSH_MS);
}

// The cell's output, ending in a newline when there is any, for a message that follows it.
function outputLines(run) {
  return run.output === "" || run.output.endsWith("\n") ? run.output : `${run.output}\n`;
}

function flushPending(run) {
  clearTimeout(run.flushTimer);
  run.flushTimer = null;
  if (run.pending === "") return;
  send({ jsonrpc: "2.0", method: "frank/output", params: { callId: run.callId, text: run.pending } });
  run.pending = "";
}

function finish(run, result) {
  if (run.done) return;
  run.done = true;
  flushPending(run);
  clearTimeout(run.cellTimer);
  if (kernel.run === run) kernel.run = null;
  runs.delete(run.callId);
  run.resolve(result);
}

function cancelOutstanding() {
  for (const requestId of outstanding.keys()) {
    send({ jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId, reason: "Cancelled" } });
  }
  outstanding.clear();
}

function teardown() {
  cancelOutstanding();
  terminateWorker();
}

function onWorkerMessage(worker, msg) {
  // A cell's continuation can call a tool after the cell has finished, so no live run owns that call.
  if (msg.type === "tool") {
    callHost(worker, msg, kernel.run?.id === msg.runId ? kernel.run : null);
    return;
  }
  if (msg.type === "config") {
    callConfig(worker, msg, kernel.run?.id === msg.runId ? kernel.run : null);
    return;
  }
  const run = kernel.run;
  if (!run || run.done || msg.runId !== run.id) return;
  switch (msg.type) {
    case "text":
      appendOutput(run, msg.chunk);
      return;
    case "syncEnd":
      run.inSync = false;
      if (run.timeoutPending) onCellTimeout(run, run.secs);
      return;
    case "result":
      if (msg.timedOut) {
        run.inSync = false;
        onCellTimeout(run, run.secs);
        return;
      }
      if (!msg.ok) {
        finish(run, errorResult(run.output + msg.error));
        return;
      }
      if (msg.value !== null) appendOutput(run, msg.value + "\n");
      finish(run, okResult(run.output));
      return;
  }
}

function callHost(worker, msg, run) {
  const requestId = `e${++nestedSeq}`;
  outstanding.set(requestId, { thread: worker.thread, toolId: msg.toolId });
  const params = { sessionId: run ? run.sessionId : sessionId, name: msg.name, arguments: msg.arguments };
  if (run && run.toolCallId !== null) params.parentToolCallId = run.toolCallId;
  send({ jsonrpc: "2.0", id: requestId, method: "frank/tools/call", params });
}

function callConfig(worker, msg, run) {
  const requestId = `e${++nestedSeq}`;
  outstanding.set(requestId, { thread: worker.thread, configRequestId: msg.requestId });
  const params = { sessionId: run ? run.sessionId : sessionId, op: msg.op, args: msg.args };
  if (run && run.toolCallId !== null) params.parentToolCallId = run.toolCallId;
  send({ jsonrpc: "2.0", id: requestId, method: "frank.config/call", params });
}

function onHostAnswer(msg) {
  // Requests die with their worker (terminateWorker clears them), so a late answer finds nothing here.
  const entry = outstanding.get(msg.id);
  if (!entry) return;
  outstanding.delete(msg.id);
  if (entry.configRequestId !== undefined) {
    entry.thread.postMessage({
      type: "configResult",
      requestId: entry.configRequestId,
      result: msg.result ?? null,
      error: msg.error != null ? String(msg.error.message ?? msg.error) : null,
    });
    return;
  }
  const failed = msg.error != null;
  const text = failed ? String(msg.error.message ?? "") : joinText(msg.result);
  const isError = failed || msg.result?.isError === true;
  entry.thread.postMessage({ type: "toolResult", toolId: entry.toolId, text, isError });
}

// A worker thread cannot be terminated while it runs a cell's synchronous part (Bun 1.3 crashes the whole process),
// so a timeout in that window waits for the worker's own vm timeout, which carries the same deadline.
function onCellTimeout(run, secs) {
  if (run.done) return;
  if (run.inSync) {
    run.timeoutPending = true;
    return;
  }
  // The namespace lives in the worker, so it is lost with it.
  teardown();
  finish(run, errorResult(`${outputLines(run)}cell timed out after ${secs} s; the kernel restarted and its variables are gone`));
}

async function execute(run, args) {
  if (run.done) {
    // Cancelled while queued: the cell never starts, but a cancel still resets the namespace.
    terminateWorker();
    return run.finished;
  }
  kernel.run = run;
  const secs = args.timeoutSecs ?? cellTimeoutSecs;
  const ms = Math.min(secs * 1000, MAX_TIMER_MS);
  run.secs = secs;
  run.deadline = Date.now() + ms;
  run.cellTimer = setTimeout(() => onCellTimeout(run, secs), ms);
  if (args.reset) terminateWorker();
  const worker = kernel.worker ?? startWorker();
  try {
    await Promise.race([worker.ready, run.finished]);
  } catch (error) {
    finish(run, errorResult(run.output + error.message));
    return run.finished;
  }
  if (!run.done) {
    run.inSync = true;
    worker.thread.postMessage({ type: "run", runId: run.id, code: args.code, deadline: run.deadline });
  }
  return run.finished;
}

async function callTool(params, id) {
  if (params.name !== "js") throw new RpcError(-32602, `unknown tool: ${params.name}`);
  const args = params.arguments;
  if (!isObject(args) || typeof args.code !== "string") throw invalid("arguments.code must be a string");
  if (args.timeoutSecs !== undefined && !(typeof args.timeoutSecs === "number" && args.timeoutSecs > 0)) {
    throw invalid("arguments.timeoutSecs must be a positive number");
  }
  if (args.reset !== undefined && typeof args.reset !== "boolean") throw invalid("arguments.reset must be a boolean");

  const meta = isObject(params._meta) ? params._meta : {};
  if (typeof meta["frank/sessionId"] === "string") sessionId = meta["frank/sessionId"];
  const run = newRun(id, meta);
  runs.set(id, run);

  const turn = queue.then(() => execute(run, args));
  queue = turn.then(noop, noop);
  return turn;
}

function onCancelled(params) {
  const run = runs.get(params?.requestId);
  if (!run) return;
  if (kernel.run === run) teardown();
  finish(run, errorResult("cell cancelled"));
}

const handlers = new Map([
  [
    "initialize",
    (params) => ({
      protocolVersion: params.protocolVersion ?? PROTOCOL_VERSION,
      capabilities: { tools: {}, experimental: { frank: { protocol: 1 } } },
      serverInfo: { name: "js", version: "1" },
    }),
  ],
  ["tools/list", () => ({ tools: [TOOL] })],
  ["tools/call", callTool],
  ["ping", () => ({})],
]);

const notificationHandlers = new Map([
  ["notifications/initialized", noop],
  ["notifications/cancelled", onCancelled],
]);

function paramsOf(msg) {
  const params = msg.params ?? {};
  if (!isObject(params)) throw invalid("params must be an object");
  return params;
}

function rpcErrorOf(error) {
  if (error instanceof RpcError) return { code: error.code, message: error.message };
  return { code: -32603, message: error?.message ?? String(error) };
}

function answer(msg) {
  // The executor runs now, not in a microtask: a cancel on the next line must find the call it names.
  new Promise((resolve) => {
    const handler = handlers.get(msg.method);
    if (!handler) throw new RpcError(-32601, `method not found: ${msg.method}`);
    resolve(handler(paramsOf(msg), msg.id));
  })
    .then(
      (result) => send({ jsonrpc: "2.0", id: msg.id, result }),
      (error) => send({ jsonrpc: "2.0", id: msg.id, error: rpcErrorOf(error) }),
    );
}

function onLine(line) {
  if (line.trim() === "") return;
  let msg;
  try {
    msg = JSON.parse(line);
  } catch {
    send({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } });
    return;
  }
  if (!isObject(msg)) {
    send({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "invalid request" } });
    return;
  }
  if (typeof msg.method === "string") {
    if ("id" in msg) answer(msg);
    else notificationHandlers.get(msg.method)?.(msg.params);
    return;
  }
  if ("id" in msg && ("result" in msg || "error" in msg)) {
    onHostAnswer(msg);
    return;
  }
  send({ jsonrpc: "2.0", id: msg.id ?? null, error: { code: -32600, message: "invalid request" } });
}

readline.createInterface({ input: process.stdin }).on("line", onLine).on("close", () => {
  terminateWorker();
  process.stdout.write("", () => process.exit(0));
});
