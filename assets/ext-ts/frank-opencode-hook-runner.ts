/**
 * Runs one plugin's hook for one Frank hook event. Reads a `HookRequest` on stdin and
 * writes one `HookOutput` to stdout.
 *
 * Usage: `bun frank-opencode-hook-runner.ts <plugin-file> [hook-key]`
 *
 * Without a hook key, the key is the one the plugin format uses for the Frank event: `PreToolUse` runs
 * `tool.execute.before`, `PostToolUse` runs `tool.execute.after`, `UserPromptSubmit` runs
 * `chat.message`, and `SessionStart` and `Stop` run `event`. An explicit key must be that key.
 */

import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import {
	block,
	claimStdout,
	errorText,
	fail,
	isRecord,
	parseHookRequest,
	readStdin,
	type HookInput,
	type HookOutput,
	type Json,
} from "./frank-hook-conversion.ts";

type Handler = (input: Json, output: Json) => unknown;

const KEY_FOR_EVENT: Record<HookInput["event"], string> = {
	PreToolUse: "tool.execute.before",
	PostToolUse: "tool.execute.after",
	UserPromptSubmit: "chat.message",
	SessionStart: "event",
	Stop: "event",
};

async function findHandler(exports: Json, key: string): Promise<Handler | undefined> {
	for (const value of Object.values(exports)) {
		if (typeof value !== "function") continue;
		// A plugin factory is async, so its hooks arrive a microtask later.
		const plugin: unknown = await value({ project: {}, directory: process.cwd(), worktree: process.cwd(), client: {}, $: undefined, hooks: {} });
		if (!isRecord(plugin)) continue;
		const hooks = isRecord(plugin.hooks) ? plugin.hooks : plugin;
		const handler = hooks[key];
		if (typeof handler === "function") return handler as Handler;
	}
	return undefined;
}

/** Calls the plugin's handler with the shape its key takes, and turns the result into a verdict. */
async function invoke(input: HookInput, handler: Handler, sessionID: string): Promise<HookOutput> {
	switch (input.event) {
		case "PreToolUse": {
			const call = input.toolCall;
			const output: Json = { args: { ...call.arguments } };
			const before = JSON.stringify(call.arguments);
			try {
				await handler({ tool: call.name, sessionID, callID: call.id }, output);
			} catch (error) {
				return block(errorText(error));
			}
			return JSON.stringify(output.args) !== before ? { type: "rewrite", arguments: output.args as Json } : { type: "pass" };
		}
		case "PostToolUse": {
			const call = input.toolCall;
			const text = input.content.map((part) => (part.type === "text" && typeof part.text === "string" ? part.text : "")).join("");
			const output: Json = { title: call.name, output: text, metadata: isRecord(input.details) ? input.details : {} };
			await handler({ tool: call.name, sessionID, callID: call.id, args: call.arguments }, output);
			return output.output !== text ? { type: "edit", content: [{ type: "text", text: String(output.output) }] } : { type: "pass" };
		}
        case "UserPromptSubmit": {
            const output: Json = { message: {}, parts: [{ type: "text", text: input.prompt }] };
            try {
                await handler({ sessionID }, output);
            } catch (error) {
                return block(errorText(error));
            }
            const context = output.additionalContext;
            return typeof context === "string" && context.trim() !== ""
                ? { type: "context", additionalContext: context }
                : { type: "pass" };
        }
		case "SessionStart":
			await handler({ event: { type: "session.created", properties: { sessionID } } }, {});
			return { type: "pass" };
        case "Stop":
            try {
                const output: Json = {};
                await handler({ event: { type: "session.idle", properties: { sessionID } } }, output);
                const reason = typeof output.additionalContext === "string" && output.additionalContext.trim() !== ""
                    ? output.additionalContext
                    : typeof output.reason === "string" ? output.reason : undefined;
                return reason === undefined ? { type: "pass" } : block(reason);
            } catch (error) {
                return block(errorText(error));
            }
	}
}

async function main(): Promise<void> {
	const [pluginFile, explicitKey] = process.argv.slice(2);
	if (pluginFile === undefined) fail("usage: frank-opencode-hook-runner.ts <plugin-file> [hook-key]");
	const request = parseHookRequest(await readStdin());
	const input = request.input;
	const hookKey = explicitKey ?? KEY_FOR_EVENT[input.event];
	if (KEY_FOR_EVENT[input.event] !== hookKey) fail(`${hookKey} does not fire on ${input.event}`);
	const write = claimStdout();
	// The plugin file is named at runtime on argv, so its module cannot be a static import.
	const exports: Json = await import(pathToFileURL(resolve(pluginFile)).href);
	const handler = await findHandler(exports, hookKey);
	if (handler === undefined) fail(`${pluginFile} does not register ${hookKey}`);
	await write(await invoke(input, handler, request.sessionId));
	process.exit(0);
}

main().catch((error: unknown) => fail(errorText(error)));
