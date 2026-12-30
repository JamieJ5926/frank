/**
 * Frank's hook wire contract for the TypeScript runners: the request a hook reads, the pi event each
 * Frank event becomes, and the `HookOutput` a verdict turns into.
 */

export type Json = Record<string, unknown>;

export interface ToolCall {
	id: string;
	name: string;
	arguments: Json;
}

export type HookInput =
	| { event: "SessionStart"; reason: string }
	| { event: "UserPromptSubmit"; prompt: string }
	| { event: "PreToolUse"; toolCall: ToolCall; parentToolCallId?: string }
	| {
			event: "PostToolUse";
			toolCall: ToolCall;
			content: Json[];
			details?: unknown;
			isError: boolean;
			parentToolCallId?: string;
	  }
	| { event: "Stop"; stopHookActive: boolean; message: Json };

export interface HookRequest {
	sessionId: string;
	input: HookInput;
}

export type HookOutput =
  | { type: "pass" }
  | { type: "block"; reason: string }
  | { type: "rewrite"; arguments: Json }
  | { type: "edit"; content?: unknown; details?: unknown; isError?: unknown }
  | { type: "context"; additionalContext: string };

export type PiEventName = "session_start" | "message_start" | "tool_call" | "tool_result" | "agent_end";

export interface PiCall {
	event: PiEventName;
	payload: Json;
}

const FRANK_EVENTS: readonly string[] = ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop"];

export function isRecord(value: unknown): value is Json {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function errorText(error: unknown): string {
	return error instanceof Error ? error.message : String(error);
}

export function parseHookRequest(text: string): HookRequest {
	const value: unknown = JSON.parse(text);
	if (!isRecord(value) || typeof value.sessionId !== "string" || !isRecord(value.input)) {
		throw new Error("hook request needs a sessionId and an input object");
	}
	const input = value.input;
	const event = input.event;
	if (typeof event !== "string" || !FRANK_EVENTS.includes(event)) {
		throw new Error(`unknown hook event: ${String(event)}`);
	}
	if ((event === "PreToolUse" || event === "PostToolUse") && !isRecord(input.toolCall)) {
		throw new Error(`${event} needs a toolCall`);
	}
	return { sessionId: value.sessionId, input: input as unknown as HookInput };
}

/** Maps a Frank tool name to the name a pi hook author writes. */
export function canonicalToolName(raw: string): string {
	if (raw === "run" || raw === "shell_run") return "bash";
	if (raw === "run_subagents") return "task";
	return raw;
}

function toolFields(call: ToolCall, parentToolCallId: string | undefined): Json {
	return { toolName: canonicalToolName(call.name), toolCallId: call.id, parentToolCallId, input: call.arguments };
}

/** The pi event a Frank event fires, with the payload the pi listener receives. */
export function piCall(input: HookInput): PiCall {
	switch (input.event) {
		case "SessionStart":
			return { event: "session_start", payload: { type: "session_start", reason: input.reason } };
		case "UserPromptSubmit":
			return {
				event: "message_start",
				payload: { type: "message_start", message: { role: "user", content: input.prompt } },
			};
		case "PreToolUse":
			return {
				event: "tool_call",
				payload: { type: "tool_call", ...toolFields(input.toolCall, input.parentToolCallId) },
			};
		case "PostToolUse":
			return {
				event: "tool_result",
				payload: {
					type: "tool_result",
					...toolFields(input.toolCall, input.parentToolCallId),
					content: input.content,
					details: input.details,
					isError: input.isError,
				},
			};
		case "Stop":
			return { event: "agent_end", payload: { type: "agent_end", messages: [input.message] } };
	}
}
export function block(reason: string): HookOutput {
	return { type: "block", reason };
}

export function blockOutput(verdict: unknown): HookOutput | undefined {
	if (!isRecord(verdict) || verdict.block !== true) return undefined;
	const reason = typeof verdict.reason === "string" && verdict.reason !== "" ? verdict.reason : "Blocked by hook";
	return block(reason);
}

export function lifecycleOutput(event: HookInput["event"], verdict: unknown): HookOutput | undefined {
  const blocked = blockOutput(verdict);
  if (blocked) return blocked;
  if (!isRecord(verdict)) return undefined;
  if (event === "UserPromptSubmit" && typeof verdict.additionalContext === "string" && verdict.additionalContext.trim() !== "") {
    return { type: "context", additionalContext: verdict.additionalContext };
  }
  if (event === "Stop" && (verdict.continue === true || typeof verdict.reason === "string")) {
    const reason = typeof verdict.additionalContext === "string" && verdict.additionalContext.trim() !== ""
      ? verdict.additionalContext
      : typeof verdict.reason === "string" && verdict.reason.trim() !== "" ? verdict.reason : "Continue";
    return block(reason);
  }
  return undefined;
}

export async function readStdin(): Promise<string> {
	const chunks: Buffer[] = [];
	for await (const chunk of process.stdin) chunks.push(Buffer.from(chunk));
	return Buffer.concat(chunks).toString("utf-8");
}

/** Exits 1 after one diagnostic line on stderr; the caller reports the failure. */
export function fail(message: string): never {
	console.error(message);
	process.exit(1);
}

/**
 * Routes every stdout write to stderr so hook diagnostics never reach the protocol. The returned
 * writer is the only path to the real stdout.
 */
export function claimStdout(): (output: HookOutput) => Promise<void> {
	const protocol = process.stdout.write.bind(process.stdout);
	process.stdout.write = ((chunk: string | Uint8Array, done?: (error?: Error) => void) =>
		process.stderr.write(chunk, done)) as typeof process.stdout.write;
	console.log = console.info = console.debug = (...values: unknown[]) => console.error(...values);
	return (output) => {
		const { promise, resolve } = Promise.withResolvers<void>();
		protocol(`${JSON.stringify(output)}\n`, () => resolve());
		return promise;
	};
}
