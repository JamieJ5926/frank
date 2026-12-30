#!/usr/bin/env bun

import { type HostGate, MAX_REDIRECTS, assertAllowed, bareHost, nextHop } from "./net.ts";
import { collapse, documentTitle, htmlToText, isHtml, truncateBytes } from "./text.ts";

const PROTOCOL_VERSION = "2025-06-18";
const SERVER_NAME = "frank-browser";
const SERVER_VERSION = "0.1.0";

const TOOL_NAME = "browser_read";
const TOOL_DESCRIPTION =
  "Fetch an http(s) URL and return the page title and its readable text.";
const FAILURE_PREFIX = "browser_read failed: ";
const REQUEST_TIMEOUT_MS = 15_000;
const USER_AGENT = "frank_browser/0.1.0";

type WireId = string | number;

type ReadArgs = { readonly url: string; readonly max_bytes: number };

type ParsedArgs =
  | { readonly ok: true; readonly args: ReadArgs }
  | { readonly ok: false; readonly error: string };

type Policy = {
  readonly gate: HostGate;
  readonly maxBytes: number;
  readonly maxBytesCeiling: number;
};

type ArgvResult =
  | { readonly ok: true; readonly policy: Policy }
  | { readonly ok: false; readonly error: string };

const ALLOW_HOST_FLAG = "--allow-host";
const MAX_BYTES_FLAG = "--max-bytes";
const MAX_BYTES_CEILING_FLAG = "--max-bytes-ceiling";

function clampBytes(value: number, ceiling: number): number {
  return Math.min(Math.max(Math.trunc(value), 1), ceiling);
}

function parseBytes(value: string): number | null {
  const n = /^\d+$/.test(value) ? Number(value) : Number.NaN;
  return Number.isSafeInteger(n) && n >= 1 ? n : null;
}

function parseArgv(argv: readonly string[]): ArgvResult {
  const bytes = new Map<string, number>();
  const hosts: string[] = [];
  for (let i = 0; i < argv.length; i += 2) {
    const flag = argv[i];
    const value = argv[i + 1];
    const known =
      flag === ALLOW_HOST_FLAG || flag === MAX_BYTES_FLAG || flag === MAX_BYTES_CEILING_FLAG;
    if (!known) {
      return { ok: false, error: `unknown argument ${flag}` };
    }
    if (value === undefined || value === "") {
      return { ok: false, error: `${flag} requires a value` };
    }
    if (flag === ALLOW_HOST_FLAG) {
      hosts.push(bareHost(value.toLowerCase()));
      continue;
    }
    if (bytes.has(flag)) {
      return { ok: false, error: `${flag} given more than once` };
    }
    const n = parseBytes(value);
    if (n === null) {
      return {
        ok: false,
        error: `${flag} must be a positive integer, got ${JSON.stringify(value)}`,
      };
    }
    bytes.set(flag, n);
  }
  const maxBytes = bytes.get(MAX_BYTES_FLAG);
  if (maxBytes === undefined) {
    return { ok: false, error: `${MAX_BYTES_FLAG} is required` };
  }
  const maxBytesCeiling = bytes.get(MAX_BYTES_CEILING_FLAG);
  if (maxBytesCeiling === undefined) {
    return { ok: false, error: `${MAX_BYTES_CEILING_FLAG} is required` };
  }
  return {
    ok: true,
    policy: {
      gate: hosts.length === 0 ? { kind: "public" } : { kind: "listed", hosts: new Set(hosts) },
      maxBytes: clampBytes(maxBytes, maxBytesCeiling),
      maxBytesCeiling,
    },
  };
}

function field(value: unknown, key: string): unknown {
  if (typeof value !== "object" || value === null) {
    return undefined;
  }
  return Reflect.get(value, key);
}

function isHttpUrl(url: string): boolean {
  return url.startsWith("http://") || url.startsWith("https://");
}

function parseReadArgs(raw: unknown, policy: Policy): ParsedArgs {
  const rawUrl = field(raw, "url");
  if (typeof rawUrl !== "string") {
    return { ok: false, error: "requires a string url" };
  }
  const url = rawUrl.trim();
  if (!isHttpUrl(url)) {
    return {
      ok: false,
      error: `requires an http(s) url, got ${JSON.stringify(url.slice(0, 200))}`,
    };
  }
  const rawMax = field(raw, "max_bytes");
  if (rawMax !== undefined && rawMax !== null && typeof rawMax !== "number") {
    return { ok: false, error: "max_bytes must be an integer" };
  }
  const maxBytes =
    typeof rawMax === "number" ? clampBytes(rawMax, policy.maxBytesCeiling) : policy.maxBytes;
  return { ok: true, args: { url, max_bytes: maxBytes } };
}

/// One request with `redirect: manual`, re-checking every hop. `redirect:
/// "follow"` would let a public URL hand the child an internal address that
/// this guard never sees, so each Location is validated before it is dialled
/// and the chain is capped the way `curl --max-redirs 3` is.
async function fetchChecked(url: string, gate: HostGate): Promise<Response> {
  let target = url;
  for (let hop = 0; hop <= MAX_REDIRECTS; hop += 1) {
    await assertAllowed(target, gate);
    const response = await fetch(target, {
      redirect: "manual",
      headers: {
        accept: "text/html,text/plain;q=0.9,*/*;q=0.8",
        "user-agent": USER_AGENT,
      },
      signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS),
    });
    const advance = await nextHop(
      response.status,
      response.headers.get("location"),
      target,
      gate,
    );
    if (advance === null) {
      return response;
    }
    target = advance;
  }
  throw new Error(`browser_read exceeded ${MAX_REDIRECTS} redirects for ${url.slice(0, 200)}`);
}

async function readPage(args: ReadArgs, gate: HostGate): Promise<string> {
  const response = await fetchChecked(args.url, gate);
  if (!response.ok) {
    throw new Error(`fetch returned status ${response.status} for ${args.url}`);
  }
  const body = await response.text();
  const contentType = response.headers.get("content-type") ?? "";
  const html = isHtml(contentType, body);
  const text = html ? htmlToText(body) : collapse(body);
  const title = html ? documentTitle(body) : "";
  const head =
    title === ""
      ? [`url: ${response.url}`]
      : [`title: ${title}`, `url: ${response.url}`];
  return `${head.join("\n")}\ntext:\n${truncateBytes(text, args.max_bytes)}`;
}

function reply(id: WireId, result: unknown): void {
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`);
}

function replyError(id: WireId, code: number, message: string): void {
  process.stdout.write(
    `${JSON.stringify({ jsonrpc: "2.0", id, error: { code, message } })}\n`,
  );
}

function toolResult(id: WireId, text: string, failed: boolean): void {
  reply(id, { content: [{ type: "text", text }], isError: failed });
}

async function handleCall(id: WireId, params: unknown, policy: Policy): Promise<void> {
  const rawName = field(params, "name");
  const name = typeof rawName === "string" ? rawName : "";
  if (name !== TOOL_NAME) {
    replyError(id, -32601, `unknown tool: ${name}`);
    return;
  }
  const parsed = parseReadArgs(field(params, "arguments"), policy);
  if (!parsed.ok) {
    toolResult(id, `${FAILURE_PREFIX}${parsed.error}`, true);
    return;
  }
  try {
    toolResult(id, await readPage(parsed.args, policy.gate), false);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    toolResult(id, `${FAILURE_PREFIX}${message}`, true);
  }
}

async function handleLine(line: string, policy: Policy): Promise<void> {
  let parsed: unknown;
  try {
    parsed = JSON.parse(line);
  } catch {
    return;
  }
  const rawId = field(parsed, "id");
  if (typeof rawId !== "string" && typeof rawId !== "number") {
    return;
  }
  const id: WireId = rawId;
  const rawMethod = field(parsed, "method");
  const method = typeof rawMethod === "string" ? rawMethod : "";
  if (method === "initialize") {
    const offered = field(field(parsed, "params"), "protocolVersion");
    reply(id, {
      protocolVersion: typeof offered === "string" ? offered : PROTOCOL_VERSION,
      capabilities: { tools: {}, experimental: { frank: { protocol: 1 } } },
      serverInfo: { name: SERVER_NAME, version: SERVER_VERSION },
    });
    return;
  }
  if (method === "tools/list") {
    reply(id, {
      tools: [
        {
          name: TOOL_NAME,
          description: TOOL_DESCRIPTION,
          inputSchema: {
            type: "object",
            properties: {
              url: { type: "string" },
              max_bytes: { type: "integer", minimum: 1, maximum: policy.maxBytesCeiling },
            },
            required: ["url"],
          },
        },
      ],
    });
    return;
  }
  if (method === "tools/call") {
    await handleCall(id, field(parsed, "params"), policy);
    return;
  }
  replyError(id, -32601, `unknown method: ${method}`);
}

async function main(): Promise<void> {
  const parsed = parseArgv(process.argv.slice(2));
  if (!parsed.ok) {
    process.stderr.write(`browser: ${parsed.error}\n`);
    process.exit(2);
  }
  const decoder = new TextDecoder();
  let buf = "";
  for await (const chunk of Bun.stdin.stream()) {
    buf += decoder.decode(chunk as Uint8Array, { stream: true });
    let idx = buf.indexOf("\n");
    while (idx >= 0) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (line.length > 0) {
        await handleLine(line, parsed.policy);
      }
      idx = buf.indexOf("\n");
    }
  }
}

main();
