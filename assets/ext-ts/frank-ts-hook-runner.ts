/**
 * Runs one pi-style TypeScript hook file for one Frank hook event. Reads a `HookRequest` on stdin,
 * loads the hook with the pi shim in place, dispatches the matching pi event, and writes one
 * `HookOutput` to stdout.
 *
 * Usage: `bun frank-ts-hook-runner.ts <hook-file>`
 */

import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { isExtEvent } from "./host.ts";
import { piShimPlugin } from "./plugin.ts";
import {
  blockOutput,
  claimStdout,
  errorText,
  fail,
  isRecord,
  lifecycleOutput,
  parseHookRequest,
  piCall,
  readStdin,
  type HookOutput,
  type Json,
  type PiCall,
} from "./frank-hook-conversion.ts";

type Listener = (event: Json, ctx: Json) => unknown;

const RESULT_FIELDS = ["content", "details", "isError"] as const;

function makePi(listeners: Map<string, Listener[]>) {
	return {
		on(event: string, listener: Listener): void {
			if (typeof listener !== "function") throw new TypeError(`on(${event}) needs a handler`);
			if (!isExtEvent(event) && event !== "message_start") {
				console.error(`unsupported pi event: ${event}`);
				return;
			}
			listeners.set(event, [...(listeners.get(event) ?? []), listener]);
		},
	};
}

function mergeResult(payload: Json, verdict: unknown, edit: Json): void {
	if (!isRecord(verdict)) return;
	for (const field of RESULT_FIELDS) {
		if (verdict[field] === undefined) continue;
		payload[field] = verdict[field];
		edit[field] = verdict[field];
	}
}

async function dispatch(listeners: Map<string, Listener[]>, call: PiCall): Promise<HookOutput> {
	const payload = call.payload;
	const before = JSON.stringify(payload.input);
	const edit: Json = {};
	const ctx: Json = {
		cwd: process.cwd(),
		hasUI: false,
		mode: "print",
		ui: { notify: (message: unknown) => console.error(String(message)) },
	};
  for (const listener of listeners.get(call.event) ?? []) {
    const verdict = await listener(payload, ctx);
    const lifecycle = call.event === "message_start" ? lifecycleOutput("UserPromptSubmit", verdict) : call.event === "agent_end" ? lifecycleOutput("Stop", verdict) : undefined;
    const blocked = lifecycle ?? blockOutput(verdict);
    if (blocked) return blocked;
    if (call.event === "tool_result") mergeResult(payload, verdict, edit);
  }
	if (call.event === "tool_call" && JSON.stringify(payload.input) !== before) {
		return { type: "rewrite", arguments: payload.input as Json };
	}
	if (call.event === "tool_result" && Object.keys(edit).length > 0) {
		return { type: "edit", ...edit };
	}
	return { type: "pass" };
}

async function main(): Promise<void> {
	const hookFile = process.argv[2];
	if (hookFile === undefined) fail("usage: frank-ts-hook-runner.ts <hook-file>");
	const request = parseHookRequest(await readStdin());
	const call = piCall(request.input);
	const write = claimStdout();
	Bun.plugin(piShimPlugin());
	// The hook file is named at runtime on argv, so its module cannot be a static import.
	const hook: Json = await import(pathToFileURL(resolve(hookFile)).href);
	const init: unknown = hook.default;
	if (typeof init !== "function") fail("hook file must default-export a function");
	const listeners = new Map<string, Listener[]>();
	await init(makePi(listeners));
	await write(await dispatch(listeners, call));
	process.exit(0);
}

main().catch((error: unknown) => fail(errorText(error)));
