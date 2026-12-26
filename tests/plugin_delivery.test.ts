import { afterEach, mock, test } from "node:test";
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createConnection } from "node:net";

const logDir = mkdtempSync(join(tmpdir(), "hcom-plugin-delivery-"));
const previousDir = process.env.HCOM_DIR;
const previousLaunched = process.env.HCOM_LAUNCHED;
const previousResume = process.env.HCOM_RESUME_SESSION_ID;
const previousHost = process.env.HCOM_PLUGIN_HOST_PID;
process.env.HCOM_DIR = logDir;
process.env.HCOM_LAUNCHED = "1";
// Either can be inherited from an hcom agent's shell: the tests start as a fresh launch, in a process that hosts the plugin.
delete process.env.HCOM_RESUME_SESSION_ID;
delete process.env.HCOM_PLUGIN_HOST_PID;
let calls: string[][] = [];
let pending: any[] = [];
// hcom's answer to a read while all unread mail was sent with --no-wake.
const read = (args: string[]) =>
	pending.length && pending.every(m => m.wake === false) && !args.includes("--held")
		? { messages: [], has_more: false, held: true }
		: { messages: pending, has_more: false };
// The reply to opencode-start for a held session waits until the hold is released.
const heldStarts = new Map<string, Promise<void>>();
function hold(sid: string): () => void {
	let release!: () => void;
	heldStarts.set(sid, new Promise<void>(resolve => { release = () => { heldStarts.delete(sid); resolve(); }; }));
	return release;
}
// opencode-start for these sessions replies without a name, as when hcom fails to bind.
const failedStarts = new Set<string>();
// The name hcom holds for the agent. RPCs for any other name are refused, as after `hcom start --as`.
let agentName = "test";
mock.module("node:child_process", {
	exports: {
		spawn(_command: string, args: string[]) {
			calls.push(args);
			const child = Object.assign(new EventEmitter(), {
				stdout: Object.assign(new EventEmitter(), { setEncoding() {} }),
				stderr: Object.assign(new EventEmitter(), { setEncoding() {} }), kill() {},
			});
			const respond = () => {
				const named = args.indexOf("--name");
				const refused = named >= 0 && args[named + 1] !== agentName;
				const reply = refused ? { error: `${args[named + 1]} is not attached to this process` }
					: args[0].endsWith("-start")
					? (failedStarts.has(args[args.indexOf("--session-id") + 1]) ? {} : { name: agentName, session_id: args[args.indexOf("--session-id") + 1] })
					: args.includes("--ack") ? { acked_to: Number(args[args.indexOf("--up-to") + 1]) }
					: args[0].endsWith("-read") ? read(args)
					: args[0].endsWith("-approve") ? { approve: args[args.indexOf("--command") + 1].startsWith("hcom ") } : { ok: true };
				if (args.includes("--ack") && !refused) pending = [];
				child.stdout.emit("data", JSON.stringify(reply));
				child.emit("close", 0, null);
			};
			const held = args[0].endsWith("-start") ? heldStarts.get(args[args.indexOf("--session-id") + 1]) : undefined;
			if (held) void held.then(respond); else queueMicrotask(respond);
			return child;
		},
	},
});
const { default: omp } = await import("../src/omp_plugin/hcom.ts");
const { default: pi } = await import("../src/pi_plugin/hcom.ts");
const runtimes: ReturnType<typeof runtime>[] = [];
function runtime(factory: any): {
	sent: any[];
	ctx: (kind?: string, session?: string, idle?: boolean) => any;
	emit: (name: string, event?: any, context?: any) => Promise<any>;
} {
	const handlers = new Map<string, any>();
	const sent: any[] = [];
	factory({ on: (name: string, fn: any) => handlers.set(name, fn), sendUserMessage: (text: string, options: any) => sent.push({ text, options }) });
	const ctx = (kind = "main", session = "parent", idle = false): any => ({
		agent: { kind, id: kind === "main" ? "Main" : "advisor", depth: 0 },
		cwd: logDir, sessionManager: { getSessionId: () => session, getSessionFile: () => `${session}.jsonl` },
		isIdle: () => idle, hasPendingMessages: () => true,
	});
	const r = { sent, ctx, emit: async (name: string, event: any = {}, context = ctx()) => handlers.get(name)?.(event, context) };
	runtimes.push(r);
	return r;
}
async function drain() { for (let i = 0; i < 4; i++) await new Promise<void>(resolve => setImmediate(resolve)); }
afterEach(async () => {
	for (const r of runtimes.splice(0)) await r.emit("session_shutdown", { reason: "quit" });
	await drain(); calls = []; pending = []; agentName = "test";
});

for (const [tool, factory, mode] of [["pi", pi, "steer"], ["omp", omp, "aside"]] as const) {
	test(`${tool} takes over the name \`hcom start --as\` gave its session, mid-turn`, async () => {
		const r = runtime(factory);
		await r.emit("session_start");
		agentName = "renamed";
		calls = [];
		pending = [{ event_id: 31, from: "luna", message: "FOR-RENAMED" }];
		await r.emit("agent_start");
		await settle(() => r.sent.length === 1);
		assert.ok(r.sent[0].text.includes("luna -> renamed: FOR-RENAMED"));
		assert.ok(calls.find(c => c[0] === `${tool}-start`)!.includes("parent.jsonl"), "hcom start --as drops the transcript path");
		await settle(() => calls.some(c => c[0] === `${tool}-status` && c.includes("renamed") && c.includes("active")));
	});

	test(`${tool} queues busy mail as ${mode} and ACKs only after admission`, async () => {
		const r = runtime(factory);
		await r.emit("session_start");
		pending = [{ event_id: 42, from: "sender", message: "BUSY-MAIL", intent: "inform" }];
		await r.emit("tool_result");
		assert.deepEqual(r.sent[0].options, { deliverAs: mode });
		assert.equal((calls.filter(c => c[0] === `${tool}-read` && c.includes("--ack"))).length, 0);
		const receipt = { message: { role: "user", content: r.sent[0].text } };
		if (tool === "omp") {
			await r.emit("message_end", receipt, r.ctx("sub"));
			await drain();
			assert.equal((calls.filter(c => c[0] === "omp-read" && c.includes("--ack"))).length, 0);
		}
		await r.emit("message_end", receipt);
		await drain();
		assert.equal((calls.filter(c => c[0] === `${tool}-read` && c.includes("--ack"))).length, 1);
	});
}

for (const [tool, factory] of [["pi", pi], ["omp", omp]] as const) {
	test(`${tool} delivers --no-wake mail after a tool call, not at the end of a turn or while idle`, async () => {
		const r = runtime(factory);
		await r.emit("session_start");
		pending = [{ event_id: 51, from: "luna", message: "HELD-MAIL", wake: false }];
		await r.emit("turn_end");
		await r.emit("agent_settled", {}, r.ctx("main", "parent", true));
		await drain();
		assert.equal(r.sent.length, 0);
		await r.emit("tool_result");
		assert.ok(r.sent[0].text.includes("HELD-MAIL"));
	});
}

test("OMP depth-zero advisor and child callbacks cannot bind, stop, report, or consume parent mail", async () => {
	const parent = runtime(omp), child = runtime(omp);
	await parent.emit("session_start");
	const before = calls.length;
	pending = [{ event_id: 42, from: "sender", message: "PARENT-ONLY" }];
	for (const event of ["session_start", "session_switch", "session_branch", "agent_start", "input", "before_agent_start", "tool_call", "tool_result", "turn_end", "agent_end", "session_shutdown"]) {
		await child.emit(event, { text: "<hcom>", toolName: "bash", input: {} }, child.ctx("sub", "child"));
	}
	for (const event of ["tool_call", "tool_result"]) await parent.emit(event, { toolName: "read", input: {} }, parent.ctx("sub"));
	await drain();
	assert.equal((calls).length, before);
	assert.equal((child.sent).length, 0);
	assert.equal((parent.sent).length, 0);
	await parent.emit("tool_result");
	assert.ok((parent.sent[0].text).includes("PARENT-ONLY"));
});

test("OMP new/switch/branch rebinds and shutdown stops only the current parent", async () => {
	const r = runtime(omp);
	await r.emit("session_start");
	await r.emit("session_switch", {}, r.ctx("main", "new"));
	await r.emit("session_switch", {}, r.ctx());
	await r.emit("session_branch", {}, r.ctx("main", "branch"));
	assert.deepEqual(calls.filter(c => c[0] === "omp-start").map(c => c[c.indexOf("--session-id") + 1]), ["parent", "new", "parent", "branch"]);
	assert.equal((calls.filter(c => c[0] === "omp-stop")).length, 0);
	await r.emit("session_shutdown", {}, r.ctx("sub", "child"));
	assert.equal((calls.filter(c => c[0] === "omp-stop")).length, 0);
	await r.emit("session_shutdown");
	assert.deepEqual(calls.filter(c => c[0] === "omp-stop"), [["omp-stop", "--name", "test", "--reason", "shutdown", "--soft"]]);
});

const { HcomPlugin: opencode1, default: opencodeModule } = await import("../src/opencode_plugin/hcom.ts");
const acks = () => calls.filter(c => c[0] === "opencode-read" && c.includes("--ack")).map(c => Number(c[c.indexOf("--up-to") + 1]));
const statuses = () => calls.filter(c => c[0] === "opencode-status" && c.includes("--status")).map(c => c[c.indexOf("--status") + 1]);
async function settle(check: () => boolean) {
	for (let i = 0; i < 200 && !check(); i++) await new Promise<void>(resolve => setImmediate(resolve));
	assert.ok(check(), "condition not reached");
}
const openCodeCleanups: (() => Promise<void>)[] = [];
afterEach(async () => { for (const cleanup of openCodeCleanups.splice(0)) await cleanup(); });
async function openCode1(promptResult: any = {}) {
	const prompts: any[] = [];
	const approvals: any[] = [];
	const client = {
		session: {
			promptAsync: async (req: any) => (prompts.push(req), promptResult),
			status: async () => ({ data: {} }),
			get: async () => ({ data: {} }),
		},
		postSessionIdPermissionsPermissionId: async (req: any) => (approvals.push(req), {}),
	};
	const hooks: any = await opencode1({ client } as any);
	openCodeCleanups.push(() => hooks.dispose());
	const event = (type: string, properties: any) => hooks.event({ event: { type, properties } });
	const userMessage = (sessionID: string, text: string) => ({ info: { id: `m-${sessionID}`, sessionID, role: "user" }, parts: [{ id: `p-${sessionID}`, type: "text", text }] });
	await event("session.created", { info: { id: "parent" } });
	return { hooks, prompts, approvals, event, userMessage };
}

test("OpenCode acks mail only when its own session's request carries it", async () => {
	const oc = await openCode1();
	pending = [{ event_id: 5, from: "luna", message: "PARENT-MAIL" }];
	await oc.event("session.status", { sessionID: "parent", status: { type: "idle" } });
	await settle(() => oc.prompts.length === 1);
	const text = oc.prompts[0].body.parts[0].text;
	assert.ok(text.includes("PARENT-MAIL"));
	// A subagent's request neither acks the parent's mail nor gets the bootstrap.
	await oc.hooks["experimental.chat.messages.transform"]({}, { messages: [oc.userMessage("child", text)] });
	await drain();
	assert.deepEqual(acks(), []);
	await oc.hooks["experimental.chat.messages.transform"]({}, { messages: [oc.userMessage("parent", text)] });
	await settle(() => acks().length === 1);
	assert.deepEqual(acks(), [5]);
});

test("OpenCode delivers --no-wake mail after a tool call, not while idle", async () => {
	const oc = await openCode1();
	const after = (sessionID: string) => oc.hooks["tool.execute.after"]({ sessionID, tool: "bash", callID: "c", args: {} }, {});
	const reads = () => calls.filter(c => c[0] === "opencode-read").length;
	pending = [{ event_id: 51, from: "luna", message: "BEFORE-BIND", wake: false }];
	await after("parent");
	assert.ok(oc.prompts[0].body.parts[0].text.includes("BEFORE-BIND"), "mail held since before the first prompt");
	await oc.hooks["experimental.chat.messages.transform"]({}, { messages: [oc.userMessage("parent", oc.prompts[0].body.parts[0].text)] });
	await settle(() => acks().length === 1);
	pending = [];
	await oc.event("session.status", { sessionID: "parent", status: { type: "idle" } });
	await drain();
	calls.length = 0;
	oc.prompts.length = 0;
	await after("parent");
	assert.equal(reads(), 0, "no RPC per tool call without held mail");
	pending = [{ event_id: 52, from: "luna", message: "HELD-MAIL", wake: false }];
	await oc.event("session.status", { sessionID: "parent", status: { type: "idle" } });
	await settle(() => reads() === 1);
	await drain();
	assert.equal(oc.prompts.length, 0);
	await oc.event("session.status", { sessionID: "parent", status: { type: "busy" } });
	await after("child");
	assert.equal(oc.prompts.length, 0, "a subagent's tool call takes nothing");
	await after("parent");
	assert.ok(oc.prompts[0].body.parts[0].text.includes("HELD-MAIL"));
});

test("OpenCode keeps mail unread when promptAsync resolves with an error", async () => {
	const oc = await openCode1({ error: { name: "ProviderAuthError" } });
	pending = [{ event_id: 6, from: "luna", message: "REFUSED" }];
	await oc.event("session.status", { sessionID: "parent", status: { type: "idle" } });
	await settle(() => oc.prompts.length === 1);
	await drain();
	assert.deepEqual(acks(), []);
	// Released at once, so the next idle edge delivers again.
	await oc.event("session.status", { sessionID: "parent", status: { type: "idle" } });
	await settle(() => oc.prompts.length === 2);
});

test("OpenCode redelivers a dropped prompt once the grace period passes, a bounded number of times", async () => {
	mock.timers.enable({ apis: ["setInterval", "Date"], now: 1_000_000 });
	try {
		const oc = await openCode1();
		const idle = () => oc.event("session.status", { sessionID: "parent", status: { type: "idle" } });
		const advance = async (ms: number) => { for (let t = 0; t < ms; t += 5_000) { mock.timers.tick(5_000); await drain(); } };
		pending = [{ event_id: 10, from: "luna", message: "DROPPED" }];
		await idle();
		await settle(() => oc.prompts.length === 1);
		// OpenCode drops the prompt; its last idle edge lands inside the grace period.
		await idle();
		await drain();
		assert.equal(oc.prompts.length, 1);
		await advance(15_000);
		await settle(() => oc.prompts.length === 2);
		await advance(120_000);
		assert.equal(oc.prompts.length, 4);
		assert.deepEqual(acks(), []);
	} finally {
		mock.timers.reset();
	}
});

test("OpenCode takes over the name `hcom start --as` gave its session, mid-turn", async () => {
	const oc = await openCode1();
	await oc.event("session.status", { sessionID: "parent", status: { type: "busy" } });
	agentName = "renamed";
	calls = [];
	pending = [{ event_id: 31, from: "luna", message: "FOR-RENAMED" }];
	await oc.hooks["tool.execute.before"]({ sessionID: "parent", tool: "bash" }, { args: { command: "ls" } });
	await settle(() => oc.prompts.length === 1);
	assert.ok(oc.prompts[0].body.parts[0].text.includes("luna -> renamed: FOR-RENAMED"));
	const last = calls.filter(c => c[0] === "opencode-status").at(-1)!;
	assert.deepEqual([last[last.indexOf("--name") + 1], last[last.indexOf("--status") + 1]], ["renamed", "active"]);
});

test("OpenCode stays blocked until every pending permission is answered", async () => {
	const oc = await openCode1();
	await oc.event("permission.asked", { id: "per_1", sessionID: "parent", permission: "bash" });
	await oc.event("permission.asked", { id: "per_2", sessionID: "parent", permission: "edit" });
	await oc.event("permission.replied", { sessionID: "parent", requestID: "per_1", reply: "once" });
	pending = [{ event_id: 7, from: "luna", message: "WAIT" }];
	await oc.event("permission.asked", { id: "per_3", sessionID: "other", permission: "bash" });
	await drain();
	assert.equal(statuses().at(-1), "blocked");
	assert.equal(oc.prompts.length, 0);
	await oc.event("permission.replied", { sessionID: "parent", requestID: "per_2", reply: "once" });
	await settle(() => oc.prompts.length === 1 && statuses().at(-1) === "listening");
});

test("OpenCode answers hcom's own bash requests once and leaves others to the user", async () => {
	const oc = await openCode1();
	await oc.event("permission.asked", { id: "per_h", sessionID: "parent", permission: "bash", metadata: { command: "hcom send @luna -- hi" } });
	assert.deepEqual(oc.approvals.map(a => [a.path.permissionID, a.body.response]), [["per_h", "once"]]);
	assert.equal(statuses().includes("blocked"), false);
	await oc.event("permission.asked", { id: "per_r", sessionID: "parent", permission: "bash", metadata: { command: "rm -rf build" } });
	assert.equal(oc.approvals.length, 1);
	assert.equal(statuses().at(-1), "blocked");
});

test("OpenCode fills a typed bodyless wake and acks it in the same request", async () => {
	const oc = await openCode1();
	pending = [{ event_id: 8, from: "luna", message: "BODY" }];
	const messages = [oc.userMessage("parent", "<hcom>[request #8] luna -> test</hcom>")];
	await oc.hooks["experimental.chat.messages.transform"]({}, { messages });
	assert.ok(messages[0].parts[0].text.includes("luna -> test: BODY"));
	await settle(() => acks().length === 1);
	// Request-local edits: a later request gets the same text back, not a new read.
	const again = [oc.userMessage("parent", "<hcom>[request #8] luna -> test</hcom>")];
	await oc.hooks["experimental.chat.messages.transform"]({}, { messages: again });
	assert.equal(again[0].parts[0].text, messages[0].parts[0].text);
	assert.equal(calls.filter(c => c[0] === "opencode-read" && !c.includes("--ack")).length, 1);
});

// The plugin remembers the location that bound a session, for the life of the process: each test gets its own.
let openCode2Locations = 0;
function openCode2(directory = `/project/${++openCode2Locations}`, workspaceID?: string) {
	const hooks: Record<string, any> = {};
	const prompts: any[] = [];
	const queue: any[] = [];
	let wake: (() => void) | null = null;
	const push = (type: string, data: any) => { queue.push({ type, data }); wake?.(); };
	const registration = { dispose() {} };
	const ctx: any = {
		location: { directory, workspaceID },
		agent: { transform: async () => registration },
		session: {
			hook: async (name: string, cb: any) => ((hooks[name] = cb), registration),
			prompt: async (input: any) => (prompts.push(input), { id: input.id }),
			switchModel: async () => {},
			get: async ({ sessionID }: any) => ({ id: sessionID, parentID: sessionID.startsWith("old-sub") ? "old-main" : undefined }),
		},
		tool: { hook: async (name: string, cb: any) => ((hooks[name] = cb), registration) },
		event: {
			async *subscribe({ signal }: { signal: AbortSignal }) {
				while (!signal.aborted) {
					if (queue.length) { yield queue.shift(); continue; }
					await new Promise<void>(resolve => { wake = resolve; signal.addEventListener("abort", () => resolve(), { once: true }); });
				}
			},
		},
	};
	return { ctx, hooks, prompts, push };
}

test("OpenCode 2 steers mail, acks on inbox delivery, and fills a wake in the prompt hook", async () => {
	const { ctx, hooks, prompts, push } = openCode2();
	const cleanup = await opencodeModule.setup(ctx);
	openCodeCleanups.push(cleanup);
	push("session.created", { sessionID: "s2" });
	await settle(() => calls.some(c => c[0] === "opencode-start"));
	pending = [{ event_id: 9, from: "luna", message: "V2-MAIL" }];
	push("session.execution.succeeded", { sessionID: "s2" });
	await settle(() => prompts.length === 1);
	assert.equal(prompts[0].delivery, "steer");
	assert.ok(prompts[0].id.startsWith("msg_"));
	push("session.inbox.delivered", { sessionID: "s2", inboxID: "msg_someone_else" });
	await drain();
	assert.deepEqual(acks(), []);
	push("session.inbox.delivered", { sessionID: "s2", inboxID: prompts[0].id });
	await settle(() => acks().length === 1);
	pending = [{ event_id: 10, from: "luna", message: "WAKE-BODY" }];
	const draft = { sessionID: "s2", messageID: "msg_typed", prompt: { text: "<hcom>" } };
	await hooks.prompt(draft);
	assert.ok(draft.prompt.text.includes("WAKE-BODY"));
	// Acked once the filled prompt is delivered, not when it is filled.
	await drain();
	assert.equal(acks().length, 1);
	push("session.inbox.delivered", { sessionID: "s2", inboxID: "msg_typed" });
	await settle(() => acks().length === 2);
});

test("OpenCode 2 delivers --no-wake mail after a tool call", async () => {
	const { ctx, hooks, prompts, push } = openCode2();
	openCodeCleanups.push(await opencodeModule.setup(ctx));
	push("session.created", { sessionID: "s3" });
	await settle(() => calls.some(c => c[0] === "opencode-start"));
	pending = [{ event_id: 53, from: "luna", message: "HELD-MAIL", wake: false }];
	push("session.execution.succeeded", { sessionID: "s3" });
	await settle(() => calls.some(c => c[0] === "opencode-read"));
	await drain();
	assert.equal(prompts.length, 0);
	await hooks["execute.after"]({ sessionID: "s3", tool: "bash" });
	assert.ok(prompts[0].text.includes("HELD-MAIL"));
});

const starts = () => calls.filter(c => c[0] === "opencode-start").map(c => c[c.indexOf("--session-id") + 1]);
// OpenCode can import the plugin module again when it reloads it.
const freshModule = async () => (await import(`${"../src/opencode_plugin/hcom.ts"}?reload=${Math.random()}`) as typeof import("../src/opencode_plugin/hcom.ts")).default;

test("OpenCode 2 never binds a subagent's session, in any plugin copy", async () => {
	const seen = openCode2();
	openCodeCleanups.push(await opencodeModule.setup(seen.ctx));
	seen.push("session.created", { sessionID: "sub1", parentID: "main1" });
	seen.push("session.execution.started", { sessionID: "sub1" });
	await drain();
	// A copy loaded for the subagent's own directory did not see it created.
	const late = openCode2();
	openCodeCleanups.push(await (await freshModule()).setup(late.ctx));
	late.push("session.execution.started", { sessionID: "sub1" });
	// Nor did any copy, when the subagent is from before the process started.
	late.push("session.execution.started", { sessionID: "old-sub1" });
	await drain();
	assert.deepEqual(starts(), []);
	seen.push("session.created", { sessionID: "main2" });
	await settle(() => starts().length === 1);
	assert.deepEqual(starts(), ["main2"]);
});

test("OpenCode 2 binds a new conversation the user prompts, but not while busy or for a subagent", async () => {
	const seen = openCode2();
	openCodeCleanups.push(await opencodeModule.setup(seen.ctx));
	const type = (sessionID: string) => seen.hooks.prompt({ sessionID, messageID: "msg_x", prompt: { text: "hello" } });
	seen.push("session.created", { sessionID: "first" });
	await settle(() => starts().length === 1);
	// Opening a session is not a switch: only a prompt in it is.
	seen.push("session.created", { sessionID: "second" });
	await drain();
	await type("old-sub3");
	seen.push("session.execution.started", { sessionID: "first" });
	await drain();
	await type("second");
	assert.deepEqual(starts(), ["first"]);
	seen.push("session.execution.succeeded", { sessionID: "first" });
	await drain();
	await type("second");
	assert.deepEqual(starts(), ["first", "second"]);
	// Going back binds the earlier conversation again.
	await type("first");
	assert.deepEqual(starts(), ["first", "second", "first"]);
});

test("OpenCode never binds a subagent's session", async () => {
	const get = async ({ path }: any) => ({ data: { parentID: path.id === "old-sub2" ? "main3" : undefined } });
	const hooks: any = await opencode1({ client: { session: { get }, tui: {} } } as any);
	openCodeCleanups.push(() => hooks.dispose());
	const event = (type: string, properties: any) => hooks.event({ event: { type, properties } });
	await event("session.status", { sessionID: "old-sub2", status: { type: "busy" } });
	await event("session.created", { info: { id: "sub2", parentID: "main3" } });
	await event("session.status", { sessionID: "sub2", status: { type: "busy" } });
	await drain();
	assert.deepEqual(starts(), []);
	await event("session.created", { info: { id: "main3" } });
	assert.deepEqual(starts(), ["main3"]);
});

test("OpenCode 2 binds the session again and delivers pending mail when it reloads the plugin at the same location", async () => {
	const first = openCode2("/project/reload");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s3" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	// OpenCode evicted the idle directory and loaded the plugin again: no session event follows.
	pending = [{ event_id: 9, from: "luna", message: "AFTER-RELOAD" }];
	const second = openCode2("/project/reload");
	openCodeCleanups.push(await (await freshModule()).setup(second.ctx));
	await settle(() => second.prompts.length === 1);
	assert.deepEqual(starts(), ["s3", "s3"]);
	assert.equal(second.prompts[0].sessionID, "s3");
	assert.ok(second.prompts[0].text.includes("AFTER-RELOAD"));
	second.push("session.deleted", { sessionID: "s3" });
	await settle(() => calls.some(c => c[0] === "opencode-stop"));
	await openCodeCleanups.pop()!();
	// A deleted session is not bound again.
	const third = openCode2("/project/reload");
	openCodeCleanups.push(await (await freshModule()).setup(third.ctx));
	await drain();
	assert.deepEqual(starts(), ["s3", "s3"]);
});

test("OpenCode 2 does not bind at load a session deleted while the plugin there was unbound", async () => {
	const first = openCode2("/project/deleted-unbound");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s20" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	// The reload's bind fails, so the plugin there is unbound when the session is deleted.
	failedStarts.add("s20");
	const second = openCode2("/project/deleted-unbound");
	openCodeCleanups.push(await (await freshModule()).setup(second.ctx));
	await settle(() => starts().length === 2);
	failedStarts.delete("s20");
	second.push("session.deleted", { sessionID: "s20" });
	await drain();
	await openCodeCleanups.pop()!();
	const third = openCode2("/project/deleted-unbound");
	openCodeCleanups.push(await (await freshModule()).setup(third.ctx));
	await drain();
	assert.deepEqual(starts(), ["s20", "s20"]);
});

test("OpenCode 2 stops a session deleted while a reload binds it", async () => {
	const first = openCode2("/project/deleted-reloading");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s23" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	// The deletion arrives before the reload's bind has its turn.
	const second = openCode2("/project/deleted-reloading");
	openCodeCleanups.push(await (await freshModule()).setup(second.ctx));
	second.push("session.deleted", { sessionID: "s23" });
	await settle(() => calls.some(c => c[0] === "opencode-stop"));
	assert.deepEqual(starts(), ["s23", "s23"]);
	await openCodeCleanups.pop()!();
	openCodeCleanups.push(await (await freshModule()).setup(openCode2("/project/deleted-reloading").ctx));
	await drain();
	assert.deepEqual(starts(), ["s23", "s23"]);
});

test("OpenCode 2 does not bind a session from another location when it loads the plugin there", async () => {
	const first = openCode2();
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s4" });
	await settle(() => starts().length === 1);
	pending = [{ event_id: 10, from: "luna", message: "FOR-S4" }];
	const second = openCode2();
	openCodeCleanups.push(await opencodeModule.setup(second.ctx));
	await drain();
	assert.deepEqual(starts(), ["s4"]);
	assert.deepEqual(second.prompts, []);
});

test("OpenCode 2 does not bind the session at load in another workspace of the same directory", async () => {
	const first = openCode2("/project/shared", "wrk_1");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s5" });
	await settle(() => starts().length === 1);
	const second = openCode2("/project/shared", "wrk_2");
	openCodeCleanups.push(await opencodeModule.setup(second.ctx));
	await drain();
	assert.deepEqual(starts(), ["s5"]);
});

test("OpenCode 2 binds at load only the session the agent bound last", async () => {
	const first = openCode2("/project/first");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s6" });
	await settle(() => starts().length === 1);
	// The agent moves to a session at another location.
	const second = openCode2("/project/second");
	openCodeCleanups.push(await opencodeModule.setup(second.ctx));
	second.push("session.created", { sessionID: "s7" });
	await settle(() => starts().length === 2);
	await openCodeCleanups.pop()!();
	await openCodeCleanups.pop()!();
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/first").ctx));
	await drain();
	assert.deepEqual(starts(), ["s6", "s7"]);
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/second").ctx));
	await settle(() => starts().length === 3);
	assert.deepEqual(starts(), ["s6", "s7", "s7"]);
});

test("OpenCode 2 does not bind a session at load after the session moved to another location", async () => {
	const first = openCode2("/project/origin");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s8" });
	await settle(() => starts().length === 1);
	first.push("session.moved", { sessionID: "s8", location: { directory: "/project/destination" } });
	await drain();
	await openCodeCleanups.pop()!();
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/origin").ctx));
	await drain();
	assert.deepEqual(starts(), ["s8"]);
});

test("OpenCode 2 does not bind a session at load after it moved while a reload was binding it", async () => {
	const first = openCode2("/project/moving");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s9" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	const release = hold("s9");
	const second = openCode2("/project/moving");
	openCodeCleanups.push(await opencodeModule.setup(second.ctx));
	await settle(() => starts().length === 2);
	second.push("session.moved", { sessionID: "s9", location: { directory: "/project/elsewhere" } });
	await drain();
	release();
	await drain();
	await openCodeCleanups.pop()!();
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/moving").ctx));
	await drain();
	assert.deepEqual(starts(), ["s9", "s9"]);
});

test("OpenCode 2 binds at load a moved session that the destination bound before the source saw the move", async () => {
	const source = openCode2("/project/move-source");
	openCodeCleanups.push(await opencodeModule.setup(source.ctx));
	source.push("session.created", { sessionID: "s21" });
	await settle(() => starts().length === 1);
	// The destination binds the session; the source sees session.moved while that bind is in progress.
	const release = hold("s21");
	const destination = openCode2("/project/move-destination");
	openCodeCleanups.push(await opencodeModule.setup(destination.ctx));
	destination.push("session.status", { sessionID: "s21", status: { type: "busy" } });
	await settle(() => starts().length === 2);
	source.push("session.moved", { sessionID: "s21", location: { directory: "/project/move-destination" } });
	await drain();
	release();
	await drain();
	while (openCodeCleanups.length) await openCodeCleanups.pop()!();
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/move-destination").ctx));
	await settle(() => starts().length === 3);
	assert.deepEqual(starts(), ["s21", "s21", "s21"]);
});

test("OpenCode 2 binds at load a moved session after the destination gets its own copy of the move", async () => {
	const source = openCode2("/project/copy-source");
	openCodeCleanups.push(await opencodeModule.setup(source.ctx));
	source.push("session.created", { sessionID: "s22" });
	await settle(() => starts().length === 1);
	const destination = openCode2("/project/copy-destination");
	openCodeCleanups.push(await opencodeModule.setup(destination.ctx));
	destination.push("session.status", { sessionID: "s22", status: { type: "busy" } });
	await settle(() => starts().length === 2);
	// OpenCode 2 sends the move to the source and to the destination.
	const move = { sessionID: "s22", location: { directory: "/project/copy-destination" } };
	source.push("session.moved", move);
	destination.push("session.moved", move);
	await drain();
	while (openCodeCleanups.length) await openCodeCleanups.pop()!();
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/copy-destination").ctx));
	await settle(() => starts().length === 3);
	assert.deepEqual(starts(), ["s22", "s22", "s22"]);
});

test("OpenCode 2 does not bind at load a moved session when only the destination saw the move", async () => {
	const source = openCode2("/project/unseen-move-source");
	openCodeCleanups.push(await opencodeModule.setup(source.ctx));
	source.push("session.created", { sessionID: "s24" });
	await settle(() => starts().length === 1);
	// The source is unloaded, so only the destination gets the move.
	await openCodeCleanups.pop()!();
	const destination = openCode2("/project/unseen-move-destination");
	openCodeCleanups.push(await opencodeModule.setup(destination.ctx));
	destination.push("session.moved", { sessionID: "s24", location: { directory: "/project/unseen-move-destination" } });
	await drain();
	openCodeCleanups.push(await (await freshModule()).setup(openCode2("/project/unseen-move-source").ctx));
	await drain();
	assert.deepEqual(starts(), ["s24"]);
});

test("OpenCode 2 binds at load the session hcom bound last when binds overlap", async () => {
	const first = openCode2("/project/early");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s10" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	// A reload starts binding s10; a bind for s11 at another location is requested before that reply comes back.
	const release = hold("s10");
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/early").ctx));
	await settle(() => starts().length === 2);
	const late = openCode2("/project/late");
	openCodeCleanups.push(await opencodeModule.setup(late.ctx));
	late.push("session.created", { sessionID: "s11" });
	await drain();
	release();
	await settle(() => starts().length === 3);
	await drain();
	while (openCodeCleanups.length) await openCodeCleanups.pop()!();
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/early").ctx));
	await drain();
	assert.deepEqual(starts(), ["s10", "s10", "s11"]);
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/late").ctx));
	await settle(() => starts().length === 4);
	assert.deepEqual(starts(), ["s10", "s10", "s11", "s11"]);
});

test("OpenCode 2 does not bind at load a session that a bind in progress replaces", async () => {
	const first = openCode2("/project/a");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s12" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	const release = hold("s13");
	const other = openCode2("/project/b");
	openCodeCleanups.push(await opencodeModule.setup(other.ctx));
	other.push("session.created", { sessionID: "s13" });
	await settle(() => starts().length === 2);
	// Loaded while s13 is binding: the record still names s12 here.
	openCodeCleanups.push(await opencodeModule.setup(openCode2("/project/a").ctx));
	await drain();
	release();
	await drain();
	assert.deepEqual(starts(), ["s12", "s13"]);
});

test("OpenCode 2 binds a prompted session once when the reload it waited on binds nothing", async () => {
	const first = openCode2("/project/c");
	openCodeCleanups.push(await opencodeModule.setup(first.ctx));
	first.push("session.created", { sessionID: "s14" });
	await settle(() => starts().length === 1);
	await openCodeCleanups.pop()!();
	const release = hold("s15");
	const other = openCode2("/project/d");
	openCodeCleanups.push(await opencodeModule.setup(other.ctx));
	other.push("session.created", { sessionID: "s15" });
	await settle(() => starts().length === 2);
	// The reload waits to bind s14, which s15 replaces; prompts for s16 arrive meanwhile.
	const reloaded = openCode2("/project/c");
	openCodeCleanups.push(await opencodeModule.setup(reloaded.ctx));
	const prompted = [1, 2].map(i => reloaded.hooks.prompt({ sessionID: "s16", messageID: `msg_${i}`, prompt: { text: "hi" } }));
	await drain();
	release();
	await Promise.all(prompted);
	await drain();
	assert.deepEqual(starts(), ["s14", "s15", "s16"]);
});

process.on("exit", () => {
	if (previousDir === undefined) delete process.env.HCOM_DIR; else process.env.HCOM_DIR = previousDir;
	if (previousLaunched === undefined) delete process.env.HCOM_LAUNCHED; else process.env.HCOM_LAUNCHED = previousLaunched;
	if (previousResume === undefined) delete process.env.HCOM_RESUME_SESSION_ID; else process.env.HCOM_RESUME_SESSION_ID = previousResume;
	if (previousHost === undefined) delete process.env.HCOM_PLUGIN_HOST_PID; else process.env.HCOM_PLUGIN_HOST_PID = previousHost;
	rmSync(logDir, { recursive: true, force: true });
});

const notifyPorts = () => calls.filter(c => c[0] === "opencode-start" && c.includes("--notify-port")).map(c => Number(c[c.indexOf("--notify-port") + 1]));
// A cleanup a test may run early; afterEach runs it otherwise, so a failed
// assertion cannot leave a notify server open.
function tracked(cleanup: () => Promise<void>): () => Promise<void> {
	let done: Promise<void> | null = null;
	const once = () => (done ??= cleanup());
	openCodeCleanups.push(once);
	return once;
}
// hcom wakes a plugin by opening a connection to its notify port.
function wakePort(port: number): Promise<boolean> {
	return new Promise(resolve => {
		const socket = createConnection({ host: "127.0.0.1", port });
		socket.on("connect", () => { socket.end(); resolve(true); });
		socket.on("error", () => resolve(false));
	});
}

test("OpenCode 2 keeps the agent's notify port when it evicts the location that bound last and another location stays bound", async () => {
	// Launched in a parent directory, working on a session from a subdirectory:
	// OpenCode 2 loads the plugin at both locations, and both bind the agent.
	const parent = openCode2("/project/evict");
	const sub = openCode2("/project/evict/sub");
	const disposeParent = tracked(await opencodeModule.setup(parent.ctx));
	tracked(await opencodeModule.setup(sub.ctx));
	sub.push("session.created", { sessionID: "s20" });
	parent.push("session.created", { sessionID: "s20" });
	await settle(() => notifyPorts().length === 2);
	const [port, other] = notifyPorts();
	assert.equal(port, other, "both copies register the same notify port");
	// OpenCode evicts the idle parent directory; no session event follows.
	await disposeParent();
	pending = [{ event_id: 21, from: "luna", message: "AFTER-EVICT" }];
	assert.ok(await wakePort(port), "the port hcom holds still accepts wakes");
	await settle(() => sub.prompts.length === 1);
	assert.ok(sub.prompts[0].text.includes("AFTER-EVICT"));
	assert.equal(parent.prompts.length, 0);
});

test("OpenCode 2 delivers a wake once when several locations bound the agent", async () => {
	const parent = openCode2("/project/once");
	const sub = openCode2("/project/once/sub");
	tracked(await opencodeModule.setup(parent.ctx));
	tracked(await opencodeModule.setup(sub.ctx));
	parent.push("session.created", { sessionID: "s22" });
	sub.push("session.created", { sessionID: "s22" });
	await settle(() => notifyPorts().length === 2);
	pending = [{ event_id: 23, from: "luna", message: "ONCE" }];
	assert.ok(await wakePort(notifyPorts()[0]));
	await settle(() => parent.prompts.length + sub.prompts.length === 1);
	await drain();
	assert.equal(parent.prompts.length + sub.prompts.length, 1);
});

test("OpenCode 2 closes the notify port when the last location that bound the agent unloads", async () => {
	const parent = openCode2("/project/last");
	const sub = openCode2("/project/last/sub");
	const disposeParent = tracked(await opencodeModule.setup(parent.ctx));
	const disposeSub = tracked(await opencodeModule.setup(sub.ctx));
	parent.push("session.created", { sessionID: "s24" });
	sub.push("session.created", { sessionID: "s24" });
	await settle(() => notifyPorts().length === 2);
	const port = notifyPorts()[0];
	await disposeParent();
	assert.ok(await wakePort(port));
	await disposeSub();
	assert.equal(await wakePort(port), false);
});

test("OpenCode 2 delivers a wake that arrives while another location is still binding the agent", async () => {
	const parent = openCode2("/project/joining");
	const sub = openCode2("/project/joining/sub");
	tracked(await opencodeModule.setup(parent.ctx));
	tracked(await opencodeModule.setup(sub.ctx));
	parent.push("session.created", { sessionID: "s26" });
	await settle(() => notifyPorts().length === 1);
	// The second location's bind has joined the port but not heard back yet.
	const release = hold("s26");
	sub.push("session.created", { sessionID: "s26" });
	await settle(() => notifyPorts().length === 2);
	pending = [{ event_id: 27, from: "luna", message: "MID-BIND" }];
	assert.ok(await wakePort(notifyPorts()[0]));
	await settle(() => parent.prompts.length === 1);
	release();
	await drain();
	assert.equal(parent.prompts.length + sub.prompts.length, 1);
});

test("OpenCode 2 does not deliver to a session the agent left when the location of its current session unloads", async () => {
	const first = openCode2("/project/left");
	const second = openCode2("/project/current");
	tracked(await opencodeModule.setup(first.ctx));
	const disposeSecond = tracked(await opencodeModule.setup(second.ctx));
	first.push("session.created", { sessionID: "s28" });
	await settle(() => notifyPorts().length === 1);
	// The user opens a session at another location: the agent is bound to that one now.
	second.push("session.created", { sessionID: "s29" });
	await settle(() => notifyPorts().length === 2);
	await drain();
	await disposeSecond();
	pending = [{ event_id: 30, from: "luna", message: "FOR-CURRENT" }];
	await wakePort(notifyPorts()[0]);
	await drain();
	assert.equal(first.prompts.length, 0, "the mail stays unread for the current session");
});
