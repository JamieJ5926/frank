import { AsyncLocalStorage } from "node:async_hooks";
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { piShimPlugin } from "./plugin.ts";

Object.assign(console, new console.Console({ stdout: process.stderr, stderr: process.stderr }));
Reflect.deleteProperty(console, "write");

type Json = Record<string, any>;
type Level = "error" | "warning" | "info";
type Handler = (event: Json, ctx: Ctx) => unknown;
type Flush = () => void;

const EXT_EVENTS = [
	"session_start",
	"tool_call",
	"tool_result",
	"agent_end",
	"agent_start",
	"turn_start",
	"turn_end",
	"message_start",
	"message_update",
	"message_end",
	"tool_execution_start",
	"tool_execution_update",
	"tool_execution_end",
	"session_compact",
	"session_before_compact",
	"input",
	"agent_before_settle",
	"session_shutdown",
	"model_select",
	"thinking_level_select",
	"session_info_changed",
	"mcp_servers_change",
	"agent_settled",
	"context",
	"context_with_system",
	"session_before_tree",
	"user_bash",
] as const;
type ExtEvent = (typeof EXT_EVENTS)[number];
const HOOKS: [hook: string, event: ExtEvent][] = [
	["SessionStart", "session_start"],
	["PreToolUse", "tool_call"],
	["PostToolUse", "tool_result"],
	["UserPromptSubmit", "input"],
	["Stop", "agent_before_settle"],
	["SessionEnd", "session_shutdown"],
	["Context", "context"],
	["ContextWithSystem", "context_with_system"],
	["SessionBeforeTree", "session_before_tree"],
	["UserBash", "user_bash"],
];
const TOOL_FIELDS = ["name", "label", "description", "parameters", "execute"];
const COMMAND_FIELDS = ["description", "handler"];

interface ToolRun {
	toolCall: { type: "toolCall"; id: string; name: string; arguments: unknown };
	result: { content: unknown[]; isError: boolean };
	isError: boolean;
}

interface Ctx {
	cwd: string;
	hasUI: false;
	mode: "print";
	signal: AbortSignal;
	ui: { notify(message: string): void };
	executeTool?(name: string, args: unknown, options?: { signal?: AbortSignal }): Promise<ToolRun>;
}

interface Tool {
	def: Json;
	logger: string;
}

interface Command {
	name: string;
	description: string;
	handler: (args: string, ctx: Ctx) => unknown;
	logger: string;
}

interface Sub {
	event: ExtEvent;
	handler: Handler;
	logger: string;
	warnedReturn?: boolean;
}

interface Buffer {
	tools: Tool[];
	commands: Command[];
	subs: Sub[];
}

interface CommandStore {
	lines: string[];
	prompt?: string;
}

class UnsupportedPiApiMemberError extends Error {
	member: string;

	constructor(member: string) {
		super(`Pi API member ${member} is not supported`);
		this.name = "UnsupportedPiApiMemberError";
		this.member = member;
	}
}

class RpcError extends Error {
	code: number;

	constructor(code: number, message: string) {
		super(message);
		this.name = "RpcError";
		this.code = code;
	}
}

const tools = new Map<string, Tool>();
const commands = new Map<string, Command>();
const subs: Sub[] = [];
const commandStore = new AsyncLocalStorage<CommandStore>();
const outbound = new Map<string, (error: Error | undefined, result?: Json) => void>();
const running = new Map<string, AbortController>();
// pi's turnIndex per session: reset to 0 by agent_start, reported by turn_start and turn_end, incremented after turn_end.
const turnIndexBySession = new Map<string, number>();
// Every frank/event frame runs after the one before it has settled, as pi awaits each emission.
let eventChain: Promise<void> = Promise.resolve();
let outboundSeq = 0;
// user_bash operations answered bashPending, waiting for their runOperations request.
const pendingBash = new Map<string, (signal: AbortSignal) => Promise<Json>>();
let bashSeq = 0;

function send(message: Json): void {
	process.stdout.write(`${JSON.stringify(message)}\n`);
}

function report(level: Level, logger: string, data: Json | string): void {
	send({ jsonrpc: "2.0", method: "notifications/message", params: { level, logger, data } });
}

function errorMessage(err: unknown): string {
	if (err instanceof AggregateError) return err.errors.map(errorMessage).join("\n");
	return err instanceof Error ? err.message : String(err);
}

function errorData(err: unknown): Json {
	if (err instanceof UnsupportedPiApiMemberError) {
		return { error: err.name, member: err.member, message: err.message };
	}
	if (err instanceof Error) return { error: err.name, message: errorMessage(err) };
	return { error: "Error", message: String(err) };
}

function isObj(value: unknown): value is Json {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stableJson(value: unknown): string {
	return JSON.stringify(value, (_key, v: unknown) =>
		isObj(v) ? Object.fromEntries(Object.entries(v).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) : v,
	);
}

function requireParams(params: unknown): Json {
	if (!isObj(params)) throw new RpcError(-32602, "params must be an object");
	return params;
}

function str(value: unknown, what: string): string {
	if (typeof value !== "string") throw new RpcError(-32602, `${what} must be a string`);
	return value;
}

function refuseMember(logger: string, member: string): never {
	const err = new UnsupportedPiApiMemberError(member);
	report("error", logger, errorData(err));
	throw err;
}

function refusing<T extends object>(target: T, refuse: (member: string) => never): T {
	return new Proxy(target, {
		get(t, key) {
			if (typeof key !== "string" || key in t || key === "then" || key === "toJSON") return Reflect.get(t, key);
			return () => refuse(key);
		},
	});
}

export function isExtEvent(event: unknown): event is ExtEvent {
	return EXT_EVENTS.includes(event as ExtEvent);
}

function warnUnused(obj: Json, known: string[], logger: string, what: string): void {
	for (const key of Object.keys(obj)) {
		if (!known.includes(key)) {
			report("warning", logger, { ignored: key, message: `${what} field ${key} is ignored` });
		}
	}
}

function promptText(content: unknown, logger: string): string {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) throw new TypeError("sendUserMessage needs a string or content blocks");
	return content
		.map((block) => {
			if (block?.type === "text" && typeof block.text === "string") return block.text;
			if (block?.type === "image") return refuseMember(logger, "sendUserMessage(images)");
			throw new TypeError("sendUserMessage content block must be text");
		})
		.join("\n\n");
}

function createBus() {
	const channels = new Map<string, { handler: (data: unknown) => unknown; logger: string }[]>();
	return {
		emit(channel: string, data: unknown): void {
			for (const { handler, logger } of [...(channels.get(channel) ?? [])]) {
				Promise.resolve()
					.then(() => handler(data))
					.catch((err) => report("error", logger, errorData(err)));
			}
		},
		on(channel: string, handler: (data: unknown) => unknown, logger: string): void {
			channels.set(channel, [...(channels.get(channel) ?? []), { handler, logger }]);
		},
		off(channel: string, handler: (data: unknown) => unknown): void {
			channels.set(channel, (channels.get(channel) ?? []).filter((entry) => entry.handler !== handler));
		},
		clear(): void {
			channels.clear();
		},
	};
}

const bus = createBus();

function makePi(buffer: Buffer, logger: string): Json {
	const refuse = (member: string) => refuseMember(logger, member);
	const pi = {
		registerTool(def: Json): void {
			if (!isObj(def) || typeof def.name !== "string" || typeof def.description !== "string") {
				throw new TypeError("registerTool needs name and description");
			}
			if (typeof def.execute !== "function" || !isObj(def.parameters)) {
				throw new TypeError(`registerTool ${def.name} needs execute and object parameters`);
			}
			if (buffer.tools.some((tool) => tool.def.name === def.name)) {
				throw new Error(`duplicate tool registration: ${def.name}`);
			}
			warnUnused(def, TOOL_FIELDS, logger, "registerTool");
			buffer.tools.push({ def, logger });
		},
		registerCommand(name: string, options: Json): void {
			if (typeof name !== "string" || !isObj(options) || typeof options.handler !== "function") {
				throw new TypeError("registerCommand needs a name and a handler");
			}
			if (buffer.commands.some((command) => command.name === name)) {
				throw new Error(`duplicate command registration: ${name}`);
			}
			warnUnused(options, COMMAND_FIELDS, logger, "registerCommand");
			buffer.commands.push({
				name,
				description: typeof options.description === "string" ? options.description : "",
				handler: options.handler,
				logger,
			});
		},
		on(event: string, handler: Handler): void {
			if (typeof handler !== "function") throw new TypeError(`on(${event}) needs a handler`);
			if (!isExtEvent(event)) {
				report("error", logger, errorData(new UnsupportedPiApiMemberError(event)));
				return;
			}
			buffer.subs.push({ event, handler, logger });
		},
		sendUserMessage(content: unknown, options?: unknown): void {
			const store = commandStore.getStore();
			if (!store) return refuse("sendUserMessage");
			if (store.prompt !== undefined) throw new Error("sendUserMessage may be called once per command");
			if (options !== undefined) {
				report("warning", logger, { ignored: "options", message: "sendUserMessage options are ignored" });
			}
			store.prompt = promptText(content, logger);
		},
		events: {
			emit: bus.emit,
			on: (channel: string, handler: (data: unknown) => unknown) => bus.on(channel, handler, logger),
			off: bus.off,
			clear: bus.clear,
		},
	};
	return refusing(pi, refuse);
}

interface Nest {
	parent: string;
	count: number;
}

function makeCtx(logger: string, sessionId: string, signal: AbortSignal, nest?: Nest): Ctx {
	const ctx: Ctx = {
		cwd: process.cwd(),
		hasUI: false,
		mode: "print",
		signal,
		ui: refusing(
			{
				notify(message: string): void {
					const store = commandStore.getStore();
					if (store) store.lines.push(message);
					else report("info", logger, message);
				},
			},
			(member) => refuseMember(logger, member),
		),
	};
	if (nest) {
		ctx.executeTool = (name, args, options) => {
			nest.count += 1;
			const callSignal = options?.signal ? AbortSignal.any([signal, options.signal]) : signal;
			return runNestedTool(sessionId, nest.parent, `${nest.parent}/${nest.count}`, name, args, callSignal);
		};
	}
	return refusing(ctx, (member) => refuseMember(logger, member));
}

async function runNestedTool(
	sessionId: string,
	parentToolCallId: string,
	toolCallId: string,
	name: string,
	args: unknown,
	signal: AbortSignal | undefined,
): Promise<ToolRun> {
	const toolCall = { type: "toolCall" as const, id: toolCallId, name, arguments: args };
	try {
		const result = await callHost(
			"frank/tools/call",
			{
				sessionId,
				name,
				arguments: args,
				parentToolCallId,
			},
			signal,
		);
		const isError = result?.isError === true;
		return { toolCall, result: { content: result?.content ?? [], isError }, isError };
	} catch (err) {
		const content = [{ type: "text", text: errorMessage(err) }];
		return { toolCall, result: { content, isError: true }, isError: true };
	}
}

function callHost(method: string, params: Json, signal?: AbortSignal): Promise<Json> {
	const id = `e${++outboundSeq}`;
	const { promise, resolve, reject } = Promise.withResolvers<Json>();
	if (signal?.aborted) {
		reject(new Error("tool call aborted"));
		return promise;
	}
	const finish = (error: Error | undefined, result?: Json) => {
		outbound.delete(id);
		signal?.removeEventListener("abort", onAbort);
		if (error) reject(error);
		else resolve(result as Json);
	};
	const onAbort = () => {
		send({ jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: id, reason: "Cancelled" } });
		finish(new Error("tool call aborted"));
	};
	outbound.set(id, finish);
	signal?.addEventListener("abort", onAbort, { once: true });
	send({ jsonrpc: "2.0", id, method, params });
	return promise;
}

function answerHost(msg: Json): void {
	const finish = outbound.get(String(msg.id));
	if (!finish) return;
	if (msg.error) finish(new Error(String(msg.error.message)));
	else finish(undefined, msg.result);
}

function packageEntries(dir: string): string[] {
	const manifest = join(dir, "package.json");
	if (existsSync(manifest)) {
		let parsed: { pi?: { extensions?: unknown } } | undefined;
		try {
			parsed = JSON.parse(readFileSync(manifest, "utf8"));
		} catch (err) {
			report("error", manifest, errorData(err));
		}
		const declaredList = parsed?.pi?.extensions;
		const declared = Array.isArray(declaredList) ? declaredList : [];
		const paths = declared
			.filter((path): path is string => typeof path === "string")
			.map((path) => resolve(dir, path))
			.filter((path) => existsSync(path));
		if (paths.length > 0) return paths;
	}
	for (const index of ["index.ts", "index.js"]) {
		if (existsSync(join(dir, index))) return [join(dir, index)];
	}
	return [];
}

function discover(root: string): string[] {
	const entries: string[] = [];
	for (const name of readdirSync(root).sort()) {
		const path = join(root, name);
		const stat = statSync(path, { throwIfNoEntry: false });
		if (!stat) continue;
		if (stat.isFile() && /\.(ts|js)$/.test(name)) entries.push(path);
		else if (stat.isDirectory()) entries.push(...packageEntries(path));
	}
	return entries;
}

function mergeBuffer(buffer: Buffer): void {
	for (const tool of buffer.tools) {
		if (tools.has(tool.def.name)) throw new Error(`duplicate tool registration: ${tool.def.name}`);
	}
	for (const command of buffer.commands) {
		if (commands.has(command.name)) throw new Error(`duplicate command registration: ${command.name}`);
	}
	for (const tool of buffer.tools) tools.set(tool.def.name, tool);
	for (const command of buffer.commands) commands.set(command.name, command);
	subs.push(...buffer.subs);
}

async function loadEntry(entry: string): Promise<void> {
	try {
		// Runtime-selected: each entry path is discovered on disk, so a static import cannot name it.
		const mod = await import(pathToFileURL(entry).href);
		if (typeof mod.default !== "function") throw new Error("module has no default export function");
		const buffer: Buffer = { tools: [], commands: [], subs: [] };
		await mod.default(makePi(buffer, entry));
		mergeBuffer(buffer);
	} catch (err) {
		report("error", entry, errorData(err));
	}
}

// Drops the subscriptions of hooks Frank does not fire; Frank's list arrives as capabilities.experimental.frank.hooks.
function dropUnoffered(offered: string[]): void {
	const hookOf = (event: ExtEvent) => HOOKS.find(([, e]) => e === event)?.[0];
	const dropped = new Map<string, string>();
	for (const sub of subs) {
		const hook = hookOf(sub.event);
		if (hook !== undefined && !offered.includes(hook) && !dropped.has(hook)) dropped.set(hook, sub.logger);
	}
	for (const [hook, logger] of dropped) {
		report("warning", logger, { ignored: hook, message: `hook ${hook} is not fired by Frank; its subscriptions are dropped` });
	}
	const kept = subs.filter((sub) => {
		const hook = hookOf(sub.event);
		return hook === undefined || offered.includes(hook);
	});
	subs.splice(0, subs.length, ...kept);
}

function initialize(params: unknown): Json {
	const p = requireParams(params);
	const protocolVersion = str(p.protocolVersion, "initialize protocolVersion");
	const offered = p.capabilities?.experimental?.frank?.hooks;
	if (Array.isArray(offered)) dropUnoffered(offered);
	const has = (event: ExtEvent) => subs.some((sub) => sub.event === event);
	const framed = subs.filter((sub) => !HOOKS.some(([, event]) => event === sub.event));
	const frank = {
		protocol: 1,
		hooks: HOOKS.filter(([, event]) => has(event)).map(([hook]) => hook),
		events: [...new Set(framed.map((sub) => wireName(sub.event)))],
		commands: [...commands.values()].map((command) => ({ name: command.name, description: command.description })),
		roots: { skills: [], seats: [], themes: [] },
	};
	return {
		protocolVersion,
		capabilities: {
			logging: {},
			...(tools.size > 0 ? { tools: {} } : {}),
			experimental: { frank },
		},
		serverInfo: { name: "ts", version: "1" },
	};
}

function listTools(): Json {
	return {
		tools: [...tools.values()].map(({ def }) => ({
			name: def.name,
			...(typeof def.label === "string" ? { title: def.label } : {}),
			description: def.description,
			inputSchema: JSON.parse(JSON.stringify(def.parameters)),
		})),
	};
}

function textOf(content: unknown): string {
	if (!Array.isArray(content)) return "";
	return content
		.filter((block) => block?.type === "text" && typeof block.text === "string")
		.map((block) => block.text)
		.join("\n");
}

async function callTool(params: unknown, signal: AbortSignal): Promise<Json> {
	const p = requireParams(params);
	const name = str(p.name, "tools/call name");
	const tool = tools.get(name);
	if (!tool) throw new RpcError(-32602, `unknown tool: ${name}`);
	const meta = isObj(p._meta) ? p._meta : {};
	const callId = meta.progressToken;
	if (typeof callId !== "string" && typeof callId !== "number") {
		throw new RpcError(-32602, "tools/call _meta.progressToken must be a string or number");
	}
	const toolCallId = str(meta["frank/toolCallId"], "tools/call _meta frank/toolCallId");
	const sessionId = str(meta["frank/sessionId"], "tools/call _meta frank/sessionId");

	let sent = "";
	const onUpdate = (partial: Json) => {
		const text = textOf(partial?.content);
		if (text === sent) return;
		if (text.startsWith(sent)) {
			send({ jsonrpc: "2.0", method: "frank/output", params: { callId, text: text.slice(sent.length) } });
		} else {
			send({ jsonrpc: "2.0", method: "frank/output", params: { callId, text, replace: true } });
		}
		sent = text;
	};
	const ctx = makeCtx(tool.logger, sessionId, signal, { parent: toolCallId, count: 0 });
	try {
		const result = await tool.def.execute(toolCallId, p.arguments ?? {}, signal, onUpdate, ctx);
		return { content: result?.content ?? [], isError: result?.isError === true };
	} catch (err) {
		return { content: [{ type: "text", text: errorMessage(err) }], isError: true };
	}
}

// pi's session_before_tree result as Frank's Tree answer. A field of the wrong type is left out, since Frank refuses the whole answer for one.
function treeAnswer(result: Json, logger: string): Json {
	const ignore = (key: string) =>
		report("warning", logger, { ignored: key, message: `session_before_tree result field ${key} is ignored` });
	const answer: Json = { type: "tree", cancel: result.cancel === true };
	const summary = result.summary;
	if (isObj(summary) && typeof summary.summary === "string") {
		answer.summary = { summary: summary.summary, details: summary.details };
		if (isObj(summary.usage)) answer.summary.usage = summary.usage;
		else if (summary.usage !== undefined) ignore("summary.usage");
	} else if (summary !== undefined) ignore("summary");
	for (const [key, type] of [
		["customInstructions", "string"],
		["replaceInstructions", "boolean"],
		["label", "string"],
	]) {
		if (typeof result[key] === type) answer[key] = result[key];
		else if (result[key] !== undefined) ignore(key);
	}
	return answer;
}

const INVALID_USER_BASH =
	"Invalid user_bash handler result: return undefined for local execution or exactly one valid { operations } or { result } object";

function bashResult(result: unknown): Json {
	if (!isObj(result)) throw new Error(INVALID_USER_BASH);
	const { output, exitCode, cancelled, truncated, fullOutputPath } = result;
	if (
		typeof output !== "string" ||
		(exitCode !== undefined && exitCode !== (exitCode | 0)) ||
		typeof cancelled !== "boolean" ||
		typeof truncated !== "boolean" ||
		(fullOutputPath !== undefined && typeof fullOutputPath !== "string")
	) {
		throw new Error(INVALID_USER_BASH);
	}
	return { type: "bashResult", output, exitCode, cancelled, truncated, fullOutputPath };
}

// Runs the command through an extension's BashOperations.
async function execOperations(operations: unknown, command: string, cwd: string, signal: AbortSignal): Promise<Json> {
	if (!isObj(operations) || typeof operations.exec !== "function") throw new Error(INVALID_USER_BASH);
	const decoder = new TextDecoder();
	let output = "";
	const onData = (data: Uint8Array) => {
		output += decoder.decode(data, { stream: true });
	};
	let exitCode: number | undefined;
	try {
		exitCode = (await operations.exec(command, cwd, { onData, signal })).exitCode ?? undefined;
	} catch (err) {
		if (!signal.aborted) throw err;
	}
	output += decoder.decode();
	return bashResult({ output, exitCode, cancelled: signal.aborted, truncated: false });
}

async function runHook(params: unknown, signal: AbortSignal): Promise<Json> {
	const p = requireParams(params);
	if (p.runOperations !== undefined) {
		const token = str(p.runOperations, "frank/hook runOperations");
		const pending = pendingBash.get(token);
		pendingBash.delete(token);
		if (!pending) throw new RpcError(-32603, `no pending user_bash operations: ${token}`);
		return pending(signal);
	}
	const sessionId = str(p.sessionId, "frank/hook sessionId");
	const input = isObj(p.input) ? p.input : undefined;
	const hook = str(input?.event, "frank/hook input.event");
	const event = HOOKS.find(([name]) => name === hook)?.[1];
	const hooked = event ? subs.filter((sub) => sub.event === event) : [];
	if (hooked.length === 0) throw new RpcError(-32021, `hook ${hook} is not declared by ts`);

	if (event === "session_start") {
		for (const sub of hooked) {
			try {
				await sub.handler(
					{ type: "session_start", reason: input?.reason },
					makeCtx(sub.logger, sessionId, signal),
				);
			} catch (err) {
				report("error", sub.logger, errorData(err));
			}
		}
		return { type: "pass" };
	}

	if (event === "session_before_tree") {
		let answer: Json = { type: "pass" };
		const errors: string[] = [];
		for (const sub of hooked) {
			try {
				const verdict = await sub.handler(
					{ type: "session_before_tree", preparation: input?.preparation, signal },
					makeCtx(sub.logger, sessionId, signal),
				);
				if (!isObj(verdict)) continue;
				answer = treeAnswer(verdict, sub.logger);
				if (answer.cancel) break;
			} catch (err) {
				report("error", sub.logger, errorData(err));
				errors.push(`${sub.logger}: ${errorMessage(err)}`);
			}
		}
		if (errors.length > 0) answer.errors = errors;
		return answer;
	}

	if (event === "user_bash") {
		const command = str(input?.command, "frank/hook input.command");
		const cwd = str(input?.cwd, "frank/hook input.cwd");
		// The handlers' ctx.signal; both this request's cancel and the run request's abort it.
		const run = new AbortController();
		signal.addEventListener("abort", () => run.abort());
		for (const sub of hooked) {
			// A failure fails the request, so Frank does not run the command.
			try {
				const verdict = await sub.handler(
					{ type: "user_bash", command, excludeFromContext: input?.excludeFromContext === true, cwd },
					makeCtx(sub.logger, sessionId, run.signal),
				);
				if (verdict === undefined) continue;
				if (!isObj(verdict) || (verdict.operations === undefined) === (verdict.result === undefined)) {
					throw new Error(INVALID_USER_BASH);
				}
				if (verdict.result !== undefined) return bashResult(verdict.result);
				const { operations } = verdict;
				if (!isObj(operations) || typeof operations.exec !== "function") throw new Error(INVALID_USER_BASH);
				const token = String(++bashSeq);
				if (!signal.aborted) {
					pendingBash.set(token, async (runSignal) => {
						runSignal.addEventListener("abort", () => run.abort());
						try {
							return await execOperations(operations, command, cwd, run.signal);
						} catch (err) {
							throw new RpcError(-32603, errorMessage(err));
						}
					});
				}
				return { type: "bashPending", token };
			} catch (err) {
				throw new RpcError(-32603, errorMessage(err));
			}
		}
		return { type: "pass" };
	}

	if (event === "input") {
		const original = str(input?.prompt, "frank/hook input.prompt");
		let text = original;
		for (const sub of hooked) {
			let verdict: unknown;
			try {
				verdict = await sub.handler(
					{ type: "input", text, source: typeof input?.source === "string" ? input.source : "interactive" },
					makeCtx(sub.logger, sessionId, signal),
				);
			} catch (err) {
				throw new RpcError(-32603, errorMessage(err));
			}
			if (!isObj(verdict)) continue;
			if (verdict.action === "transform" && typeof verdict.text === "string") text = verdict.text;
			// A handled answer ends the chain and keeps an earlier transform. Pi stops the turn here; Frank deliberately still runs it.
			if (verdict.action === "handled") return text !== original ? { type: "transform", text } : { type: "pass" };
			if (verdict.action === "block") {
				return {
					type: "block",
					reason: typeof verdict.reason === "string" && verdict.reason !== "" ? verdict.reason : "Prompt blocked",
				};
			}
		}
		if (text !== original) return { type: "transform", text };
		return { type: "pass" };
	}

	if (event === "agent_before_settle") {
		for (const sub of hooked) {
			let verdict: unknown;
			try {
				verdict = await sub.handler(
					{ type: "agent_before_settle", message: input?.message, stopHookActive: input?.stopHookActive },
					makeCtx(sub.logger, sessionId, signal),
				);
			} catch (err) {
				throw new RpcError(-32603, errorMessage(err));
			}
			// Pi's AgentBeforeSettleEventResult is BoundaryResult. `continue: true` keeps the turn going, which is Frank's Stop block.
			// BoundaryResult has no reason field, so the block reason is fixed here. Its `entries` are not mapped.
			if (isObj(verdict) && verdict.continue === true) {
				return { type: "block", reason: "An extension asked for another turn." };
			}
		}
		return { type: "pass" };
	}

	// pi's transformContext: each handler sees the messages the one before it returned, and the last list is the one sent.
	if (event === "context") {
		let messages: unknown = input?.messages;
		let replaced = false;
		for (const sub of hooked) {
			try {
				const verdict = await sub.handler({ type: "context", messages }, makeCtx(sub.logger, sessionId, signal));
				if (isObj(verdict) && Array.isArray(verdict.messages)) {
					messages = verdict.messages;
					replaced = true;
				}
			} catch (err) {
				report("error", sub.logger, errorData(err));
			}
		}
		return replaced ? { type: "messages", messages } : { type: "pass" };
	}

	if (event === "context_with_system") {
		let messages: unknown = input?.messages;
		let messagesReplaced = false;
		const originalPrompt = str(input?.systemPrompt, "frank/hook input.systemPrompt");
		let systemPrompt = originalPrompt;
		for (const sub of hooked) {
			try {
				const verdict = await sub.handler(
					{ type: "context_with_system", messages, systemPrompt },
					makeCtx(sub.logger, sessionId, signal),
				);
				if (isObj(verdict)) {
					if (typeof verdict.systemPrompt === "string") systemPrompt = verdict.systemPrompt;
					if (Array.isArray(verdict.messages)) {
						messages = verdict.messages;
						messagesReplaced = true;
					}
				}
			} catch (err) {
				report("error", sub.logger, errorData(err));
			}
		}
		if (systemPrompt !== originalPrompt) {
			return messagesReplaced ? { type: "system", systemPrompt, messages } : { type: "system", systemPrompt };
		}
		if (messagesReplaced) return { type: "messages", messages };
		return { type: "pass" };
	}

	if (event === "session_shutdown") {
		for (const sub of hooked) {
			try {
				await sub.handler({ type: "session_shutdown" }, makeCtx(sub.logger, sessionId, signal));
			} catch (err) {
				report("error", sub.logger, errorData(err));
			}
		}
		return { type: "pass" };
	}

	if (event === "tool_call") {
		const call = isObj(input?.toolCall) ? input.toolCall : undefined;
		const toolName = str(call?.name, "frank/hook toolCall.name");
		const toolCallId = str(call?.id, "frank/hook toolCall.id");
		const args = call?.arguments;
		const before = stableJson(args);
		for (const sub of hooked) {
			const toolEvent = {
				type: "tool_call",
				toolName,
				toolCallId,
				parentToolCallId: input?.parentToolCallId,
				input: args,
			};
			let verdict: unknown;
			try {
				verdict = await sub.handler(toolEvent, makeCtx(sub.logger, sessionId, signal));
			} catch (err) {
				throw new RpcError(-32603, errorMessage(err));
			}
			if (isObj(verdict) && verdict.terminate !== undefined) {
				report("warning", sub.logger, { ignored: "terminate", message: "tool_call verdict field terminate is ignored" });
			}
			if (isObj(verdict) && verdict.block === true) {
				return {
					type: "block",
					reason: typeof verdict.reason === "string" && verdict.reason !== "" ? verdict.reason : "Tool execution was blocked",
				};
			}
		}
		if (stableJson(args) !== before) return { type: "rewrite", arguments: args };
		return { type: "pass" };
	}

	const call = isObj(input?.toolCall) ? input.toolCall : undefined;
	const toolName = str(call?.name, "frank/hook toolCall.name");
	const toolCallId = str(call?.id, "frank/hook toolCall.id");
	const originalContent = JSON.stringify(input?.content);
	const originalDetails = JSON.stringify(input?.details);
	const originalIsError = input?.isError === true;
	let content: unknown = input?.content;
	let details: unknown = input?.details;
	let isError: unknown = originalIsError;
	for (const sub of hooked) {
		const toolEvent = {
			type: "tool_result",
			toolName,
			toolCallId,
			parentToolCallId: input?.parentToolCallId,
			input: call?.arguments,
			content,
			details,
			isError,
		};
		try {
			const verdict = await sub.handler(toolEvent, makeCtx(sub.logger, sessionId, signal));
			if (isObj(verdict)) {
				for (const key of ["structuredContent", "usage"]) {
					if (verdict[key] !== undefined) {
						report("warning", sub.logger, { ignored: key, message: `tool_result verdict field ${key} is ignored` });
					}
				}
				if (verdict.content !== undefined) content = verdict.content;
				if (verdict.details !== undefined && verdict.details !== null) details = verdict.details;
				if (verdict.isError !== undefined) isError = verdict.isError;
			}
		} catch (err) {
			report("error", sub.logger, errorData(err));
		}
	}
	const edit: Record<string, unknown> = {};
	if (JSON.stringify(content) !== originalContent) edit.content = content;
	if (JSON.stringify(details) !== originalDetails) edit.details = details;
	if (isError !== originalIsError) edit.isError = isError;
	if (Object.keys(edit).length > 0) return { type: "edit", ...edit };
	return { type: "pass" };
}

async function runCommand(params: unknown, signal: AbortSignal, after: Flush[]): Promise<Json> {
	const p = requireParams(params);
	const sessionId = str(p.sessionId, "frank/command sessionId");
	const name = str(p.name, "frank/command name");
	const args = str(p.args, "frank/command args");
	const command = commands.get(name);
	if (!command) throw new RpcError(-32020, `command ${name} is not declared by ts`);
	const store: CommandStore = { lines: [] };
	const ctx = makeCtx(command.logger, sessionId, signal);
	let returned: unknown;
	try {
		returned = await commandStore.run(store, () => command.handler(args, ctx));
	} catch (err) {
		throw new RpcError(-32603, errorMessage(err));
	}
	if (store.prompt !== undefined) {
		after.push(() => {
			for (const line of store.lines) {
				try {
					report("info", command.logger, line);
				} catch (err) {
					report("error", command.logger, errorData(err));
				}
			}
		});
		return { type: "turn", prompt: store.prompt };
	}
	return { type: "text", text: typeof returned === "string" ? returned : store.lines.join("\n") };
}

// Frank's name on the wire: every pi name except session_compact (Frank's compaction) and session_before_compact (Frank's compaction_start).
function wireName(event: ExtEvent): string {
	if (event === "session_compact") return "compaction";
	if (event === "session_before_compact") return "compaction_start";
	return event;
}

// Frank's frame in the shape pi hands its handler. Fields Frank does not send are optional in pi-coding-agent.ts.
function piEvent(sessionId: string, event: Json): Json {
	switch (event.type) {
		case "agent_start":
			turnIndexBySession.set(sessionId, 0);
			return event;
		case "turn_start":
			return { type: "turn_start", turnIndex: turnIndexBySession.get(sessionId) ?? 0, timestamp: Date.now() };
		case "turn_end": {
			const turnIndex = turnIndexBySession.get(sessionId) ?? 0;
			turnIndexBySession.set(sessionId, turnIndex + 1);
			return { type: "turn_end", turnIndex, message: event.message, toolResults: event.toolResults };
		}
		case "message_start":
		case "message_end":
			return { type: event.type, message: event.message };
		case "message_update":
			return { type: "message_update", message: event.event.partial, assistantMessageEvent: event.event };
		case "tool_execution_start":
			return { type: event.type, toolCallId: event.toolCallId, toolName: event.toolName, args: event.args };
		case "tool_execution_update":
			return {
				type: event.type,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				args: event.args,
				partialResult: { content: event.content, details: event.details },
			};
		case "tool_execution_end":
			return {
				type: event.type,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				result: event.result,
				isError: event.result.isError,
				durationMs: event.durationMs ?? undefined,
			};
		case "compaction_start":
			// Frank's CompactionStart frame carries no preparation data, so the pi event has no fields beyond its type.
			return { type: "session_before_compact" };
		case "compaction":
			return {
				type: "session_compact",
				compactionEntry: {
					type: "compaction",
					tokensBefore: event.tokensBefore,
					tokensAfter: event.tokensAfter,
					timestamp: event.timestamp,
				},
			};
		default:
			// agent_end: Frank's frame already has pi's shape.
			return event;
	}
}

// Observe-only: the subscribers of the frame's wire name get its pi-shaped payload and no verdict goes back.
async function runEvent(params: Json): Promise<void> {
	const type = params?.event?.type;
	const sessionId = typeof params?.sessionId === "string" ? params.sessionId : "";
	// Translated before the subscriber check: turnIndex state must follow every frame.
	const event = piEvent(sessionId, params.event);
	const matched = subs.filter((sub) => wireName(sub.event) === type);
	if (matched.length === 0) return;
	for (const sub of matched) {
		try {
			const returned = await sub.handler(event, makeCtx(sub.logger, sessionId, new AbortController().signal));
			if (returned !== undefined && (sub.event === "turn_end" || sub.event === "message_end") && !sub.warnedReturn) {
				sub.warnedReturn = true;
				report("warning", sub.logger, {
					ignored: "return",
					message: `${sub.event} handler return value is ignored until U10`,
				});
			}
		} catch (err) {
			report("error", sub.logger, errorData(err));
		}
	}
}

async function handleRequest(method: string, params: unknown, signal: AbortSignal, after: Flush[]): Promise<unknown> {
	switch (method) {
		case "initialize":
			return initialize(params);
		case "ping":
			return {};
		case "tools/list":
			return listTools();
		case "tools/call":
			return callTool(params, signal);
		case "frank/hook":
			return runHook(params, signal);
		case "frank/command":
			return runCommand(params, signal, after);
		default:
			throw new RpcError(-32601, `method not found: ${method}`);
	}
}

async function serve(msg: Json): Promise<void> {
	if (typeof msg.method !== "string") {
		if (msg.id === undefined) return;
		if ("result" in msg || "error" in msg) return answerHost(msg);
		send({ jsonrpc: "2.0", id: msg.id, error: { code: -32600, message: "invalid request" } });
		return;
	}
	if (msg.id === undefined) {
		if (msg.method === "notifications/cancelled") {
			running.get(JSON.stringify(msg.params?.requestId))?.abort();
		} else if (msg.method === "frank/event") {
			eventChain = eventChain.then(() => runEvent(msg.params)).catch((err) => report("error", "frank/event", errorData(err)));
			await eventChain;
		}
		return;
	}
	const id = msg.id;
	const key = JSON.stringify(id);
	const controller = new AbortController();
	const after: Flush[] = [];
	let sent = false;
	running.set(key, controller);
	try {
		const result = await handleRequest(msg.method, msg.params, controller.signal, after);
		if (!controller.signal.aborted) {
			send({ jsonrpc: "2.0", id, result });
			sent = true;
		}
	} catch (err) {
		if (!controller.signal.aborted) {
			const code = err instanceof RpcError ? err.code : -32603;
			send({ jsonrpc: "2.0", id, error: { code, message: errorMessage(err) } });
		}
	} finally {
		running.delete(key);
	}
	if (sent) for (const flush of after) flush();
}

function onLine(line: string): void {
	if (line.trim() === "") return;
	let msg: unknown;
	try {
		msg = JSON.parse(line);
	} catch {
		send({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } });
		return;
	}
	if (!isObj(msg)) {
		send({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "invalid request" } });
		return;
	}
	void serve(msg);
}

function onClose(): void {
	for (const controller of running.values()) controller.abort();
	for (const finish of [...outbound.values()]) finish(new Error("host closed stdin"));
	process.stdout.write("", () => process.exit(0));
}

function parseRoots(argv: string[]): string[] {
	const roots: string[] = [];
	for (let i = 0; i < argv.length; i += 2) {
		if (argv[i] !== "--root" || argv[i + 1] === undefined) {
			throw new Error("usage: host.ts --root <dir> [--root <dir> ...]");
		}
		roots.push(resolve(argv[i + 1]));
	}
	return roots.filter((root) => statSync(root, { throwIfNoEntry: false })?.isDirectory() === true);
}

async function main(): Promise<void> {
	let roots: string[];
	try {
		roots = parseRoots(process.argv.slice(2));
	} catch (err) {
		console.error(errorMessage(err));
		process.exit(2);
	}
	Bun.plugin(piShimPlugin());
	for (const root of roots) {
		let entries: string[];
		try {
			entries = discover(root);
		} catch (err) {
			report("error", root, errorData(err));
			continue;
		}
		for (const entry of entries) await loadEntry(entry);
	}
	createInterface({ input: process.stdin }).on("line", onLine).on("close", onClose);
}

if (import.meta.main) void main();
