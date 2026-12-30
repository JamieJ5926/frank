#!/usr/bin/env bun
// Replays the extension side of an ext-wire fixture against the JS kernel.
// Compare rules: contract section 8 (rules 1-12). Fixture D is the default oracle.

import { existsSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const HERE = import.meta.dir;
const REPO_ROOT = resolve(HERE, "../../../..");
const DEFAULT_FIXTURE = join(REPO_ROOT, "crates/frank-types/tests/fixtures/ext-wire-1-d.ndjson");
// The contract page is machine-specific, so FRANK_EXT_CONTRACT points the last resort at another copy of the page.
const DEFAULT_CONTRACT =
  process.env.FRANK_EXT_CONTRACT ?? join(REPO_ROOT, "contract/Extension Wire Contract.md");
const CELL_TIMEOUT_SECS = 30;
// Bound on each wait for one reply line, so a silent kernel fails the replay instead of hanging it.
const LINE_TIMEOUT_MS = 5000;
// Contract rule 2 lets a cancel follow its call at once, but then the kernel sees the cancel before the cell starts
// and the queued branch answers it. This wait lets the worker start the cell, so the cancel reaches a running cell.
const RUNNING_CELL_WAIT_MS = 300;
const PROBE_CELL_ID = 99;
const SET_PROBE_CELL_ID = 98;

interface Options {
  fixture?: string;
  runner: string;
  contract: string;
  trace: boolean;
}

interface HostLine {
  kind: "H";
  n: number;
  label?: string;
  json: unknown;
}

interface ExtLine {
  kind: "E";
  n: number;
  label?: string;
  json: unknown;
}

type Item = HostLine | ExtLine | { kind: "close"; n: number } | { kind: "exit"; n: number; code: number };

type Next = { kind: "line"; text: string } | { kind: "eof" } | { kind: "timeout" };

// What the host has sent so far: the method of each request id, and the session id from the latest _meta.
interface Sent {
  methods: Map<string, string>;
  sessionId: unknown;
}

function parseArgs(argv: string[]): Options {
  const opts: Options = { runner: join(HERE, "../runner.js"), contract: DEFAULT_CONTRACT, trace: false };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--trace") opts.trace = true;
    else if (arg === "--fixture") opts.fixture = argValue(argv, ++i, arg);
    else if (arg === "--runner") opts.runner = resolve(argValue(argv, ++i, arg));
    else if (arg === "--contract") opts.contract = argValue(argv, ++i, arg);
    else throw new Error(`unknown argument ${arg}`);
  }
  return opts;
}

function argValue(argv: string[], i: number, flag: string): string {
  if (i >= argv.length) throw new Error(`${flag} needs a value`);
  return argv[i];
}

function extractFixtureD(markdown: string): string {
  const lines = markdown.split("\n");
  const heading = lines.indexOf("### Fixture D");
  if (heading < 0) throw new Error("contract page has no '### Fixture D' heading");
  const open = lines.indexOf("```ndjson", heading);
  const close = lines.indexOf("```", open + 1);
  if (open < 0 || close < 0) throw new Error("fixture D has no ```ndjson block");
  return `${lines.slice(open + 1, close).join("\n")}\n`;
}

function loadFixture(opts: Options): { source: string; text: string } {
  if (opts.fixture) return { source: opts.fixture, text: readFileSync(opts.fixture, "utf8") };
  if (existsSync(DEFAULT_FIXTURE)) return { source: DEFAULT_FIXTURE, text: readFileSync(DEFAULT_FIXTURE, "utf8") };
  const text = extractFixtureD(readFileSync(opts.contract, "utf8"));
  const path = join(mkdtempSync(join(tmpdir(), "js-eval-replay-")), "ext-wire-1-d.ndjson");
  writeFileSync(path, text);
  return { source: `contract page ${opts.contract}, fixture D extracted to ${path}`, text };
}

function parseFixture(text: string): Item[] {
  const items: Item[] = [];
  text.split("\n").forEach((line, i) => {
    const n = i + 1;
    if (line === "" || line.startsWith("#")) return;
    const parseJson = (s: string): unknown => {
      try {
        return JSON.parse(s);
      } catch {
        throw new Error(`fixture line ${n}: not JSON: ${s}`);
      }
    };
    if (line.startsWith("H> ")) items.push({ kind: "H", n, json: parseJson(line.slice(3)) });
    else if (line.startsWith("E> ")) items.push({ kind: "E", n, json: parseJson(line.slice(3)) });
    else if (line === "H! close-stdin") items.push({ kind: "close", n });
    else if (line.startsWith("E! exit ")) items.push({ kind: "exit", n, code: Number(line.slice(8)) });
    else throw new Error(`fixture line ${n}: malformed: ${line}`);
  });
  return items;
}

function at(v: unknown, ...path: string[]): unknown {
  let cur = v;
  for (const key of path) {
    if (typeof cur !== "object" || cur === null || !Object.hasOwn(cur, key)) return undefined;
    cur = Reflect.get(cur, key);
  }
  return cur;
}

// Rule 11: every sessionId value compares as the literal <session>, at any depth.
function normalise(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(normalise);
  if (typeof v === "object" && v !== null) {
    return Object.fromEntries(
      Object.entries(v).map(([k, x]) => [k, k === "sessionId" ? "<session>" : normalise(x)]),
    );
  }
  return v;
}

// Every sessionId value the kernel echoes must equal the one the host sent, before rule 11 hides it.
function sessionIdsIn(v: unknown): unknown[] {
  if (Array.isArray(v)) return v.flatMap(sessionIdsIn);
  if (typeof v !== "object" || v === null) return [];
  return Object.entries(v).flatMap(([k, x]) => (k === "sessionId" ? [x] : sessionIdsIn(x)));
}

function sessionError(received: unknown, sent: unknown): string | null {
  return sessionIdsIn(received).every((id) => id === sent) ? null : "sessionId differs from the one sent";
}

// Canonical form with sorted keys, so key order and spacing never matter (rule 1).
function canon(v: unknown): string {
  if (Array.isArray(v)) return `[${v.map(canon).join(",")}]`;
  if (typeof v === "object" && v !== null) {
    const body = Object.keys(v)
      .sort()
      .map((k) => `${JSON.stringify(k)}:${canon(Reflect.get(v, k))}`);
    return `{${body.join(",")}}`;
  }
  return JSON.stringify(v) ?? "undefined";
}

// Lists compare as sets (rules 3 and 5).
function asSet(list: unknown[]): string {
  return JSON.stringify(list.map(canon).sort());
}

const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);

// Rule 3: ExtCaps with every default filled in. A missing key is an empty list, and every list compares as a set,
// at any depth, so the three lists in roots are covered too.
function asSets(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(canon).sort();
  if (isRecord(v)) return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, asSets(x)]));
  return v;
}

function frankCaps(frank: unknown): string {
  const given = isRecord(frank) ? frank : {};
  const roots = isRecord(given.roots) ? given.roots : {};
  const caps = {
    hooks: [],
    events: [],
    commands: [],
    ...given,
    roots: { skills: [], seats: [], themes: [], ...roots },
  };
  return canon(asSets(caps));
}

function compareInitialize(expected: unknown, received: unknown): string | null {
  if (canon(at(received, "result", "protocolVersion")) !== canon(at(expected, "result", "protocolVersion"))) {
    return "protocolVersion differs";
  }
  const frankPath = ["result", "capabilities", "experimental", "frank"];
  if (frankCaps(at(received, ...frankPath)) !== frankCaps(at(expected, ...frankPath))) {
    return "experimental.frank differs";
  }
  const toolsPath = ["result", "capabilities"];
  const hasTools = (v: unknown) => typeof v === "object" && v !== null && Object.hasOwn(v, "tools");
  if (hasTools(at(received, ...toolsPath)) !== hasTools(at(expected, ...toolsPath))) {
    return "capabilities.tools presence differs";
  }
  return null;
}

// Rule 5: name, description, property keys and required keys of each tool.
function compareToolsList(expected: unknown, received: unknown): string | null {
  const e = at(expected, "result", "tools");
  const r = at(received, "result", "tools");
  if (!Array.isArray(e) || !Array.isArray(r)) return "tools is not an array";
  if (r.length !== e.length) return `tool count ${r.length}, expected ${e.length}`;
  for (let i = 0; i < e.length; i++) {
    const name = String(at(e[i], "name"));
    if (canon(at(r[i], "name")) !== canon(at(e[i], "name"))) return `tool ${i} name differs`;
    if (canon(at(r[i], "description")) !== canon(at(e[i], "description"))) return `tool ${name} description differs`;
    const propKeys = (tool: unknown) => keysOf(at(tool, "inputSchema", "properties"));
    if (propKeys(r[i]) !== propKeys(e[i])) return `tool ${name} property keys differ`;
    const required = (tool: unknown) => {
      const list = at(tool, "inputSchema", "required");
      return asSet(Array.isArray(list) ? list : []);
    };
    if (required(r[i]) !== required(e[i])) return `tool ${name} required keys differ`;
  }
  return null;
}

function keysOf(v: unknown): string {
  return asSet(typeof v === "object" && v !== null ? Object.keys(v) : []);
}

// Every reply compares jsonrpc and id before its method narrows the rest. Rule 10 covers errors; rule 1 the rest.
// The method comes from the request the host sent.
function compareMessage(expected: unknown, received: unknown, requestMethod: string | undefined): string | null {
  if (canon(at(received, "jsonrpc")) !== canon(at(expected, "jsonrpc"))) return "jsonrpc differs";
  if (canon(at(received, "id")) !== canon(at(expected, "id"))) return "id differs";
  if (at(expected, "error") !== undefined) {
    if (at(received, "error") === undefined) return "expected an error";
    if (canon(at(received, "error", "code")) !== canon(at(expected, "error", "code"))) return "error code differs";
    if (canon(at(received, "error", "message")) !== canon(at(expected, "error", "message"))) {
      return "error message differs";
    }
    return null;
  }
  if (at(expected, "result") !== undefined) {
    if (requestMethod === "initialize") return compareInitialize(expected, received);
    if (requestMethod === "tools/list") return compareToolsList(expected, received);
  }
  return canon(normalise(expected)) === canon(normalise(received)) ? null : "differs";
}

function isOutput(json: unknown): boolean {
  return at(json, "method") === "frank/output";
}

// frank/output carries exactly params.callId and params.text, so a replace key or any other key fails.
function hasOutputParams(json: unknown): boolean {
  const params = at(json, "params");
  return typeof params === "object" && params !== null && Object.keys(params).sort().join(",") === "callId,text";
}

function outputText(json: unknown): string {
  const text = at(json, "params", "text");
  if (typeof text !== "string") throw new Error(`frank/output fixture line has no params.text`);
  return text;
}

class LineReader {
  private buf = "";
  private lines: string[] = [];
  private ended = false;
  private pending: Promise<void> | null = null;
  private readonly decoder = new TextDecoder();

  constructor(private readonly reader: ReadableStreamDefaultReader<Uint8Array>) {}

  private fill(): Promise<void> {
    this.pending ??= this.reader.read().then(({ done, value }) => {
      this.pending = null;
      if (done) {
        if (this.buf !== "") this.lines.push(this.buf);
        this.buf = "";
        this.ended = true;
        return;
      }
      this.buf += this.decoder.decode(value, { stream: true });
      const parts = this.buf.split("\n");
      this.buf = parts.pop() ?? "";
      for (const part of parts) if (part !== "") this.lines.push(part);
    });
    return this.pending;
  }

  async next(ms: number): Promise<Next> {
    const deadline = Date.now() + ms;
    for (;;) {
      const line = this.lines.shift();
      if (line !== undefined) return { kind: "line", text: line };
      if (this.ended) return { kind: "eof" };
      const left = deadline - Date.now();
      if (left <= 0) return { kind: "timeout" };
      const expiry = Promise.withResolvers<"timeout">();
      const timer: Timer = setTimeout(() => expiry.resolve("timeout"), left);
      const outcome = await Promise.race([this.fill().then(() => "read" as const), expiry.promise]);
      clearTimeout(timer);
      if (outcome === "timeout") return { kind: "timeout" };
    }
  }
}

function describe(r: Next): string {
  if (r.kind === "eof") return "<no line: child closed stdout>";
  if (r.kind === "timeout") return `<no line within ${LINE_TIMEOUT_MS} ms>`;
  return r.text;
}

function where(item: { n: number; label?: string }): string {
  return item.label ?? `line ${item.n}`;
}

// The two checks the fixture cannot make. A harness cell sets `globalThis.kernelProbe` before the cancel, and the probe
// after it checks the kernel lost that global: `typeof` is `undefined` only if the cancelled worker took the namespace
// with it. A cancel that answers but keeps the worker leaves the global set, so the probe fails.
// Like every cell in fixture D each answers twice, as frank/output and as the result.
function harnessCell(id: number, code: string, text: string, label: string): Item[] {
  return [
    {
      kind: "H",
      n: 0,
      label,
      json: {
        jsonrpc: "2.0",
        id,
        method: "tools/call",
        params: {
          name: "js",
          arguments: { code },
          _meta: { progressToken: id, "frank/sessionId": "sess-1", "frank/toolCallId": `call_${id}` },
        },
      },
    },
    { kind: "E", n: 0, label, json: { jsonrpc: "2.0", method: "frank/output", params: { callId: id, text } } },
    {
      kind: "E",
      n: 0,
      label,
      json: { jsonrpc: "2.0", id, result: { content: [{ type: "text", text }], isError: false } },
    },
  ];
}

// A fixture call that a cancel follows at once gets a harness cell first, which sets the global the cancel must reset.
function withPreCancelProbes(items: Item[]): Item[] {
  return items.flatMap((item, k) => {
    const next = items[k + 1];
    const cancelFollows = next?.kind === "H" && at(next.json, "method") === "notifications/cancelled";
    const isCall = item.kind === "H" && at(item.json, "method") === "tools/call";
    if (!isCall || !cancelFollows) return [item];
    const set = harnessCell(SET_PROBE_CELL_ID, "globalThis.kernelProbe = 1", "1\n", "probe cell before the cancel");
    return [...set, item];
  });
}

// The probe goes before the stdin close, so it runs after the fixture's last cell.
function withProbe(items: Item[]): Item[] {
  const close = items.findIndex((item) => item.kind === "close");
  const end = close < 0 ? items.length : close;
  const probe = harnessCell(PROBE_CELL_ID, "typeof kernelProbe", "undefined\n", "probe cell after the cancel");
  return [...items.slice(0, end), ...probe, ...items.slice(end)];
}

// Rules 6 and 12: consecutive frank/output lines for one callId compare by joined text.
// The chunk split is timing, so the group is complete once the received text equals the joined expectation.
async function matchOutputGroup(group: ExtLine[], reader: LineReader, sent: Sent): Promise<string | null> {
  const callId = canon(at(group[0].json, "params", "callId"));
  const want = group.map((g) => outputText(g.json)).join("");
  const expected = JSON.stringify(group[0].json);
  let got = "";
  while (got !== want) {
    const r = await reader.next(LINE_TIMEOUT_MS);
    if (r.kind !== "line") return `FAIL ${where(group[0])}: expected ${expected} got ${describe(r)}`;
    let msg: unknown;
    try {
      msg = JSON.parse(r.text);
    } catch {
      return `FAIL ${where(group[0])}: expected ${expected} got ${r.text} (not JSON)`;
    }
    const text = at(msg, "params", "text");
    const sameCall = canon(at(msg, "params", "callId")) === callId;
    if (
      !isOutput(msg) ||
      !hasOutputParams(msg) ||
      !sameCall ||
      sessionError(msg, sent.sessionId) !== null ||
      typeof text !== "string" ||
      !want.startsWith(got + text)
    ) {
      return `FAIL ${where(group[0])}: expected ${expected} got ${r.text}`;
    }
    got += text;
  }
  return null;
}

async function matchLine(item: ExtLine, reader: LineReader, sent: Sent): Promise<string | null> {
  const expected = JSON.stringify(item.json);
  const r = await reader.next(LINE_TIMEOUT_MS);
  if (r.kind !== "line") return `FAIL ${where(item)}: expected ${expected} got ${describe(r)}`;
  let received: unknown;
  try {
    received = JSON.parse(r.text);
  } catch {
    return `FAIL ${where(item)}: expected ${expected} got ${r.text} (not JSON)`;
  }
  const id = at(item.json, "id");
  const requestMethod = id === undefined ? undefined : sent.methods.get(canon(id));
  const mismatch = sessionError(received, sent.sessionId) ?? compareMessage(item.json, received, requestMethod);
  return mismatch === null ? null : `FAIL ${where(item)}: expected ${expected} got ${r.text} (${mismatch})`;
}

async function replay(items: Item[], opts: Options): Promise<number> {
  const child = Bun.spawn([process.execPath, opts.runner, "--cell-timeout-secs", String(CELL_TIMEOUT_SECS)], {
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  const stderr = new Response(child.stderr).text();
  const reader = new LineReader(child.stdout.getReader());
  const sent: Sent = { methods: new Map(), sessionId: undefined };
  let compared = 0;
  let expectedExit: number | undefined;
  let stdinClosed = false;

  const fail = async (message: string): Promise<number> => {
    child.kill();
    console.error(message);
    const err = (await stderr).trim();
    if (err !== "") console.error(`child stderr:\n${err}`);
    return 1;
  };

  try {
    for (let k = 0; k < items.length; k++) {
      const item = items[k];
      if (item.kind === "H") {
        const id = at(item.json, "id");
        const method = at(item.json, "method");
        if (typeof method === "string" && id !== undefined) sent.methods.set(canon(id), method);
        const sessionId = at(item.json, "params", "_meta", "frank/sessionId");
        if (sessionId !== undefined) sent.sessionId = sessionId;
        const followsCall = k > 0 && items[k - 1].kind === "H" && at(items[k - 1].json, "method") === "tools/call";
        if (method === "notifications/cancelled" && followsCall) {
          await Bun.sleep(RUNNING_CELL_WAIT_MS);
        }
        child.stdin.write(`${JSON.stringify(item.json)}\n`);
      } else if (item.kind === "close") {
        child.stdin.end();
        stdinClosed = true;
      } else if (item.kind === "exit") {
        expectedExit = item.code;
      } else if (isOutput(item.json)) {
        const callId = canon(at(item.json, "params", "callId"));
        const group: ExtLine[] = [item];
        while (k + 1 < items.length) {
          const next = items[k + 1];
          if (next.kind !== "E" || !isOutput(next.json) || canon(at(next.json, "params", "callId")) !== callId) break;
          group.push(next);
          k++;
        }
        const failure = await matchOutputGroup(group, reader, sent);
        if (failure !== null) return fail(failure);
        for (const g of group) {
          compared++;
          if (opts.trace) console.log(`ok ${where(g)}`);
        }
      } else {
        const failure = await matchLine(item, reader, sent);
        if (failure !== null) return fail(failure);
        compared++;
        if (opts.trace) console.log(`ok ${where(item)}`);
      }
    }

    if (!stdinClosed) child.stdin.end();
    for (;;) {
      const r = await reader.next(LINE_TIMEOUT_MS);
      if (r.kind === "eof") break;
      if (r.kind === "timeout") return fail("FAIL: child did not close stdout after stdin closed");
      return fail(`FAIL: unexpected line after the fixture ended: ${r.text}`);
    }
    const code = await child.exited;
    if (expectedExit !== undefined && code !== expectedExit) {
      return fail(`FAIL: child exited ${code}, fixture expects ${expectedExit}`);
    }
    console.log(`compared ${compared} lines, 0 failures`);
    console.log(`child exit ${code}`);
    return 0;
  } finally {
    child.kill();
  }
}

async function main(): Promise<number> {
  const opts = parseArgs(process.argv.slice(2));
  const fixture = loadFixture(opts);
  console.log(`fixture: ${fixture.source}`);
  console.log(`runner: ${opts.runner}`);
  return replay(withProbe(withPreCancelProbes(parseFixture(fixture.text))), opts);
}

main().then(
  (code) => process.exit(code),
  (err: unknown) => {
    console.error(`FAIL: ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  },
);
