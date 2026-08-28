import { createConnection, type Socket } from "node:net";

const socketPath = process.env.WREN_OMP_ACP_SOCKET;
const MAX_RECORD_BYTES = 64 * 1024;
const MAX_PENDING_BYTES = 1024 * 1024;
const MAX_PENDING_RECORDS = 256;

let socket: Socket | undefined;
let connected = false;
let pending: string[] = [];
let pendingBytes = 0;

function compact(value: unknown, limit = 2048): string | undefined {
	if (typeof value !== "string") return undefined;
	return value.length > limit ? `${value.slice(0, limit)}…` : value;
}

function pathsFrom(value: unknown): string[] {
	if (!value || typeof value !== "object") return [];
	const record = value as Record<string, unknown>;
	const paths = [record.path, record.file_path, record.filePath]
		.filter((candidate): candidate is string => typeof candidate === "string")
		.slice(0, 32);
	return [...new Set(paths)];
}

function enqueue(actor: string, record: Record<string, unknown>): void {
	if (!socketPath) return;
	let line = `${JSON.stringify({ version: 1, actor, ...record })}\n`;
	if (Buffer.byteLength(line) > MAX_RECORD_BYTES) {
		line = `${JSON.stringify({ version: 1, actor, type: record.type, truncated: true })}\n`;
	}
	if (connected && socket && socket.writableLength < MAX_PENDING_BYTES) {
		socket.write(line);
		return;
	}
	pending.push(line);
	pendingBytes += Buffer.byteLength(line);
	while (pending.length > MAX_PENDING_RECORDS || pendingBytes > MAX_PENDING_BYTES) {
		pendingBytes -= Buffer.byteLength(pending.shift() ?? "");
	}
}

function flush(): void {
	if (!connected || !socket) return;
	for (const line of pending) socket.write(line);
	pending = [];
	pendingBytes = 0;
}

if (socketPath) {
	socket = createConnection(socketPath);
	socket.unref();
	socket.on("connect", () => {
		connected = true;
		flush();
	});
	socket.on("close", () => {
		connected = false;
	});
	socket.on("error", () => {
		connected = false;
	});
}

export default function wrenAcpObserver(pi: any): void {
	let currentActor = "main";
	let responseAnnounced = false;
	let recentExplanation = "";
	const toolPaths = new Map<string, string[]>();
	const emit = (record: Record<string, unknown>) => enqueue(currentActor, record);
	const attachSession = (ctx: any) => {
		const sessionId = ctx.sessionManager?.getSessionId?.();
		currentActor = ctx.hasUI === false ? `subagent:${String(sessionId || "unknown").slice(0, 24)}` : "main";
		emit({
			type: "session_start",
			sessionId,
			sessionFile: ctx.sessionManager?.getSessionFile?.(),
			cwd: ctx.cwd,
		});
	};
	pi.on("session_start", (_event: unknown, ctx: any) => {
		attachSession(ctx);
	});
	pi.on("session_switch", (_event: unknown, ctx: any) => {
		attachSession(ctx);
	});
	pi.on("input", (event: any) => {
		recentExplanation = "";
		responseAnnounced = false;
		emit({ type: "prompt", summary: compact(event.text, 4096) });
	});
	pi.on("agent_start", () => emit({ type: "agent_start" }));
	pi.on("agent_end", () => emit({ type: "agent_end" }));
	pi.on("turn_start", () => {
		responseAnnounced = false;
		emit({ type: "turn_start" });
	});
	pi.on("turn_end", () => emit({ type: "turn_end" }));
	pi.on("message_update", (event: any) => {
		const update = event.assistantMessageEvent;
		const delta = compact(update?.delta, 4096);
		if (delta) recentExplanation = compact(`${recentExplanation}${delta}`, 4096) ?? "";
		if (!responseAnnounced) {
			responseAnnounced = true;
			emit({ type: "message_update", messageKind: typeof update?.type === "string" ? update.type : undefined });
		}
	});
	pi.on("tool_execution_start", (event: any) => {
		const paths = pathsFrom(event.args);
		if (typeof event.toolCallId === "string") {
			toolPaths.set(event.toolCallId, paths);
			while (toolPaths.size > 64) {
				const oldest = toolPaths.keys().next().value;
				if (oldest === undefined) break;
				toolPaths.delete(oldest);
			}
		}
		emit({
			type: "tool_start",
			toolCallId: event.toolCallId,
			toolName: event.toolName,
			intent: compact(event.intent, 4096) ?? compact(recentExplanation, 4096),
			summary: compact(event.args?.prompt ?? event.args?.description ?? event.args?.command, 4096),
			paths,
		});
		recentExplanation = "";
	});
	pi.on("tool_execution_update", (event: any) => {
		const paths = pathsFrom(event.args);
		if (paths.length > 0) {
			if (typeof event.toolCallId === "string") toolPaths.set(event.toolCallId, paths);
			emit({ type: "tool_update", toolCallId: event.toolCallId, toolName: event.toolName, paths });
		}
	});
	pi.on("tool_execution_end", (event: any) => {
		const paths = typeof event.toolCallId === "string" ? toolPaths.get(event.toolCallId) ?? [] : [];
		if (typeof event.toolCallId === "string") toolPaths.delete(event.toolCallId);
		emit({
			type: "tool_end",
			toolCallId: event.toolCallId,
			toolName: event.toolName,
			isError: event.isError === true,
			paths,
		});
	});
	pi.on("session_shutdown", () => {
		emit({ type: "session_shutdown" });
		flush();
	});
}
