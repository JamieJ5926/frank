// Type-only shim for @earendil-works/pi-coding-agent. It exports no runtime value:
// a value import of this package fails the importing module's link.

export type TextContent = { type: "text"; text: string };
export type ImageContent = { type: "image"; data: string; mimeType: string };

export type ExtensionMode = "print";

export interface ExtensionContext {
	cwd: string;
	hasUI: false;
	mode: ExtensionMode;
	signal: AbortSignal;
	ui: { notify(message: string): void };
}

export interface ExtensionCommandContext extends ExtensionContext {}

export interface ExecuteToolOptions {
	signal?: AbortSignal;
}

export interface ExtensionToolContext extends ExtensionContext {
	executeTool(
		name: string,
		args: Record<string, unknown>,
		options?: ExecuteToolOptions,
	): Promise<{
		toolCall: { type: "toolCall"; id: string; name: string; arguments: Record<string, unknown> };
		result: { content: (TextContent | ImageContent)[]; isError: boolean };
		isError: boolean;
	}>;
}

export interface ToolResult {
	content: (TextContent | ImageContent)[];
	isError?: boolean;
}

export type ToolUpdateCallback = (partial: { content: (TextContent | ImageContent)[] }) => void;

export interface ToolDefinition<TParams = unknown> {
	name: string;
	label?: string;
	description: string;
	parameters: TParams;
	execute(
		toolCallId: string,
		params: Record<string, unknown>,
		signal: AbortSignal,
		onUpdate: ToolUpdateCallback,
		ctx: ExtensionToolContext,
	): Promise<ToolResult> | ToolResult;
}

export interface CommandDefinition {
	description?: string;
	handler(args: string, ctx: ExtensionCommandContext): Promise<string | void> | string | void;
}

export interface SessionStartEvent {
	type: "session_start";
	reason: "startup" | "reload" | "new" | "resume" | "fork";
	previousSessionFile?: string;
}

export interface ToolCallEvent {
	type: "tool_call";
	toolName: string;
	toolCallId: string;
	parentToolCallId?: string;
	input: Record<string, unknown>;
}

export interface ToolCallEventResult {
	block?: boolean;
	reason?: string;
}

export interface ToolResultEvent {
	type: "tool_result";
	toolName: string;
	toolCallId: string;
	parentToolCallId?: string;
	input: Record<string, unknown>;
	content: (TextContent | ImageContent)[];
	details: unknown;
	isError: boolean;
}

export interface ToolResultEventResult {
	content?: (TextContent | ImageContent)[];
	details?: unknown;
	isError?: boolean;
}

export interface AgentEndEvent {
	type: "agent_end";
	messages: unknown[];
}

// Mirrors the extension-types module of the upstream harness; the lift commit's Source line names it.
// Frank sends no parentToolCallId on the tool_execution events, so pi's optional field stays optional here.
// TurnEndEvent drops pi's BoundaryState base: Frank sends none of its fields.
// AgentMessage, AssistantMessageEvent and ToolResultMessage live in pi-ai and pi-agent-core, which this shim does not carry.
export type AgentMessage = any;
export type AssistantMessageEvent = any;
export type ToolResultMessage = any;

/** Frank's subset of pi's CompactionEntry: Frank sends no id, parentId, summary or firstKeptEntryId. */
export interface CompactionEntry {
	type: "compaction";
	tokensBefore: number;
	tokensAfter: number | null;
	timestamp: string;
}

/** Fired before each model request. Returned messages replace that one request's messages; the saved session is unchanged. */
export interface ContextEvent {
	type: "context";
	messages: AgentMessage[];
}

export interface ContextEventResult {
	messages?: AgentMessage[];
}

/** Fired after `context` for the same request, with the system prompt too. */
export interface ContextWithSystemEvent {
	type: "context_with_system";
	messages: AgentMessage[];
	systemPrompt: string;
}

export interface ContextWithSystemEventResult {
	messages?: AgentMessage[];
	systemPrompt?: string;
}

/** Fired when a compaction starts. Frank's frame has no preparation data, and a return value is ignored. */
export interface SessionBeforeCompactEvent {
	type: "session_before_compact";
}

/** Fired after context compaction succeeds */
export interface SessionCompactEvent {
	type: "session_compact";
	compactionEntry: CompactionEntry;
	/** Frank does not emit fromExtension, reason or willRetry. */
	fromExtension?: boolean;
	reason?: "manual" | "threshold" | "overflow";
	willRetry?: boolean;
}

/** Fired when an agent loop starts */
export interface AgentStartEvent {
	type: "agent_start";
}

/** Fired at the start of each turn */
export interface TurnStartEvent {
	type: "turn_start";
	turnIndex: number;
	timestamp: number;
}

/** Fired at the end of each turn */
export interface TurnEndEvent {
	type: "turn_end";
	turnIndex: number;
	message: AgentMessage;
	toolResults: ToolResultMessage[];
	/** Frank does not emit messageEntryId. */
	messageEntryId?: string;
	/** Frank does not emit toolResultEntryIds. */
	toolResultEntryIds?: string[];
}

/** Fired when a message starts (user, assistant, or toolResult) */
export interface MessageStartEvent {
	type: "message_start";
	message: AgentMessage;
}

/** Fired during assistant message streaming with token-by-token updates */
export interface MessageUpdateEvent {
	type: "message_update";
	/** Frank sends the reply so far only with its start stream event. Its done and error events carry it under other names, which the host does not map. */
	message?: AgentMessage;
	assistantMessageEvent: AssistantMessageEvent;
}

/** Fired when a message ends */
export interface MessageEndEvent {
	type: "message_end";
	message: AgentMessage;
}

/** Fired when a tool starts executing */
export interface ToolExecutionStartEvent {
	type: "tool_execution_start";
	toolCallId: string;
	toolName: string;
	args: any;
	/** Set when another tool (for example a codemode script) made this call. */
	parentToolCallId?: string;
}

/** Fired during tool execution with partial/streaming output */
export interface ToolExecutionUpdateEvent {
	type: "tool_execution_update";
	toolCallId: string;
	toolName: string;
	args: any;
	partialResult: any;
	/** Set when another tool (for example a codemode script) made this call. */
	parentToolCallId?: string;
}

/** Fired when a tool finishes executing */
export interface ToolExecutionEndEvent {
	type: "tool_execution_end";
	toolCallId: string;
	toolName: string;
	result: any;
	isError: boolean;
	/** Milliseconds `execute()` took, measured with a monotonic clock; absent when the tool did not run. */
	durationMs?: number;
	/** Set when another tool (for example a codemode script) made this call. */
	parentToolCallId?: string;
}

// Mirrors the same upstream module: InputEvent, InputEventResult, AgentBeforeSettleEvent,
// AgentBeforeSettleEventResult (BoundaryResult) and SessionShutdownEvent.
// Frank sends `input.text` only, with no images or streamingBehavior. Frank's Stop frame sends message and stopHookActive, not pi's entries, context or outcome.
export interface InputEvent {
	type: "input";
	text: string;
	images?: unknown[];
	source: "interactive" | "rpc" | "extension";
	streamingBehavior?: "steer" | "followUp";
}

export type InputEventResult = { action: "continue" } | { action: "transform"; text: string; images?: unknown[] } | { action: "handled" };

export interface AgentBeforeSettleEvent {
	type: "agent_before_settle";
	message?: AgentMessage;
	stopHookActive?: boolean;
	entries?: unknown[];
	continue?: boolean;
	context?: unknown;
	outcome?: unknown;
}

export interface AgentBeforeSettleEventResult {
	entries?: unknown[];
	continue?: boolean;
}

/** Frank's SessionEnd frame carries no reason, so the host sends only the type. */
export interface SessionShutdownEvent {
	type: "session_shutdown";
	reason?: "quit" | "reload" | "new" | "resume" | "fork";
	targetSessionFile?: string;
}

// pi's session tree and user_bash types. SessionEntry and Usage live in modules this shim does not carry.
export type SessionEntry = Record<string, unknown>;
export type Usage = Record<string, unknown>;

export interface TreePreparation {
	targetId: string;
	oldLeafId: string | null;
	commonAncestorId: string | null;
	entriesToSummarize: SessionEntry[];
	userWantsSummary: boolean;
	customInstructions?: string;
	replaceInstructions?: boolean;
	label?: string;
}

/** Fired before navigating in the session tree */
export interface SessionBeforeTreeEvent {
	type: "session_before_tree";
	preparation: TreePreparation;
	signal: AbortSignal;
}

export interface SessionBeforeTreeResult {
	cancel?: boolean;
	summary?: { summary: string; details?: unknown; usage?: Usage };
	customInstructions?: string;
	replaceInstructions?: boolean;
	label?: string;
}

/** Fired when the user runs a shell command */
export interface UserBashEvent {
	type: "user_bash";
	command: string;
	excludeFromContext: boolean;
	cwd: string;
}

export interface BashOperations {
	exec: (
		command: string,
		cwd: string,
		options: {
			onData: (data: Buffer) => void;
			signal?: AbortSignal;
			timeout?: number;
			env?: NodeJS.ProcessEnv;
		},
	) => Promise<{ exitCode: number | null }>;
}

export interface BashResult {
	output: string;
	exitCode: number | undefined;
	cancelled: boolean;
	truncated: boolean;
	fullOutputPath?: string;
}

export interface UserBashEventResult {
	operations?: BashOperations;
	result?: BashResult;
}

export interface EventBus {
	emit(channel: string, data: unknown): void;
	on(channel: string, handler: (data: unknown) => unknown): void;
	off(channel: string, handler: (data: unknown) => unknown): void;
	clear(): void;
}

/** Frank sends `model` as `provider/id`; `previousModel` is `null` when there was none. */
export interface ModelSelectEvent {
	type: "model_select";
	model: string;
	previousModel: string | null;
}

export interface ThinkingLevelSelectEvent {
	type: "thinking_level_select";
	level: string;
	previousLevel: string;
}

export interface SessionInfoChangedEvent {
	type: "session_info_changed";
	name: string | null;
}

export interface McpServersChangeEvent {
	type: "mcp_servers_change";
	servers: string[];
}

export interface AgentSettledEvent {
	type: "agent_settled";
	aborted: boolean;
}

export interface ExtensionAPI {
	registerTool<TParams = unknown>(tool: ToolDefinition<TParams>): void;
	registerCommand(name: string, options: CommandDefinition): void;
	on(event: "session_start", handler: (event: SessionStartEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "tool_call", handler: (event: ToolCallEvent, ctx: ExtensionContext) => ToolCallEventResult | void): void;
	on(event: "tool_result", handler: (event: ToolResultEvent, ctx: ExtensionContext) => ToolResultEventResult | void): void;
	on(event: "agent_end", handler: (event: AgentEndEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "agent_start", handler: (event: AgentStartEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "turn_start", handler: (event: TurnStartEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "turn_end", handler: (event: TurnEndEvent, ctx: ExtensionContext) => void): void;
	on(event: "message_start", handler: (event: MessageStartEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "message_update", handler: (event: MessageUpdateEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "message_end", handler: (event: MessageEndEvent, ctx: ExtensionContext) => void): void;
	on(event: "tool_execution_start", handler: (event: ToolExecutionStartEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "tool_execution_update", handler: (event: ToolExecutionUpdateEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "tool_execution_end", handler: (event: ToolExecutionEndEvent, ctx: ExtensionContext) => unknown): void;
	on(
		event: "context",
		handler: (event: ContextEvent, ctx: ExtensionContext) => ContextEventResult | void | Promise<ContextEventResult | void>,
	): void;
	on(
		event: "context_with_system",
		handler: (
			event: ContextWithSystemEvent,
			ctx: ExtensionContext,
		) => ContextWithSystemEventResult | void | Promise<ContextWithSystemEventResult | void>,
	): void;
	on(event: "session_before_compact", handler: (event: SessionBeforeCompactEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "session_compact", handler: (event: SessionCompactEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "input", handler: (event: InputEvent, ctx: ExtensionContext) => InputEventResult | void): void;
	on(event: "agent_before_settle", handler: (event: AgentBeforeSettleEvent, ctx: ExtensionContext) => AgentBeforeSettleEventResult | void): void;
	on(event: "session_shutdown", handler: (event: SessionShutdownEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "model_select", handler: (event: ModelSelectEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "thinking_level_select", handler: (event: ThinkingLevelSelectEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "session_info_changed", handler: (event: SessionInfoChangedEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "mcp_servers_change", handler: (event: McpServersChangeEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "agent_settled", handler: (event: AgentSettledEvent, ctx: ExtensionContext) => unknown): void;
	on(event: "session_before_tree", handler: (event: SessionBeforeTreeEvent, ctx: ExtensionContext) => SessionBeforeTreeResult | void): void;
	on(event: "user_bash", handler: (event: UserBashEvent, ctx: ExtensionContext) => UserBashEventResult | void): void;
	sendUserMessage(content: string | (TextContent | ImageContent)[]): void;
	events: EventBus;
}
