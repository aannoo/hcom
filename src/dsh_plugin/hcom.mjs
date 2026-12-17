// Cordis overlay for one dedicated DSH Web or TUI process. No profile installation.
import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { createServer } from "node:net";
import { promisify } from "node:util";

export const name = "hcom";
const exec = promisify(execFile);

async function rpc(op, ...args) {
    const { stdout } = await exec("hcom", ["dsh-" + op, ...args], { timeout: 5000 });
    const result = JSON.parse(stdout);
    if (result.error) throw new Error(result.error);
    return result;
}

function input(text) {
    return {
        id: randomUUID(), role: "user", source: { kind: "hcom" },
        content: [{ type: "text", text }],
    };
}

export function apply(ctx) {
    if (process.env.HCOM_LAUNCHED === "1" && process.env.HCOM_TOOL === "dsh") {
        attach(ctx, rpc);
    }
}

export function attach(ctx, call) {
    let owner, mailbox, server, pending;
    let closed = false;
    let paused = false;
    let wakeQueued = false;
    // Serialize RPCs, including disposal during a bind or an outstanding read.
    let tail = Promise.resolve();
    function schedule(action) {
        tail = tail.then(action).catch(() => ctx.logger.warn("hcom: " + action.name + " failed"));
        return tail;
    }
    const request = (op, ...args) => call(op, "--name", mailbox, ...args);

    async function deliver() {
        if (pending?.admitted) {
            const result = await request("read", "--ack", "--up-to", String(pending.last));
            if (result.acked_to !== pending.last) throw new Error("ack mismatch");
            pending = undefined;
        }
        if (closed || paused || !mailbox || pending || owner.status !== "idle") return;
        const { messages } = await request("read");
        if (closed || owner.status !== "idle" || !messages.length) return;
        const last = messages.at(-1).event_id;
        if (!Number.isSafeInteger(last) || last <= 0) throw new Error("invalid batch");
        const text = messages.map(m => {
            const label = (m.intent || "message") + (m.thread ? ":" + m.thread : "");
            return "[" + label + " #" + m.event_id + "] " + m.from + " -> " + mailbox + ": " + m.message;
        }).join("\n");
        const message = input("<hcom>" + text + "</hcom>");
        pending = { id: message.id, last, admitted: false, claimed: false };
        try {
            owner.followup(message);
        } catch (error) {
            pending = undefined;
            throw error;
        }
    }

    function dispose() {
        if (closed) return;
        closed = true;
        server?.close();
        return schedule(async function stop() {
            if (mailbox) await request("stop", "--reason", "shutdown");
        });
    }
    ctx.effect(() => dispose);
    ctx.on("agent/disposed", ({ agent }) => {
        if (agent === owner) void dispose();
    });
    ctx.on("agent/created", async ({ agent, source }) => {
        if (closed || owner || source !== "startup" || agent.session.header.parentSession) return;
        owner = agent;
        await schedule(async function bind() {
            if (closed) return;
            server = createServer(socket => {
                socket.destroy();
                if (!wakeQueued && !closed) {
                    wakeQueued = true;
                    void schedule(async function wake() {
                        wakeQueued = false;
                        await deliver();
                    });
                }
            });
            server.listen(0, "127.0.0.1");
            await once(server, "listening");
            server.unref();
            if (closed) return;
            const result = await call("start", "--session-id", agent.session.id,
                "--cwd", process.cwd(), "--notify-port", String(server.address().port));
            mailbox = result.name;
            if (!mailbox || closed) return;
            // inject stages bootstrap for the first step without starting a paid turn.
            if (result.bootstrap) agent.inject(input(result.bootstrap));
            await deliver();
        });
    });

    ctx.on("agent/inbox/claimed", ({ agent, message }) => {
        if (agent === owner && pending && pending.id === message.id) pending.claimed = true;
    });
    ctx.on("agent/inbox/discarded", ({ agent, message }) => {
        if (agent === owner && pending && pending.id === message.id) {
            pending = undefined;
            paused = true;
        }
    });
    ctx.on("agent/status", ({ agent, status }) => {
        if (closed || agent !== owner) return;
        // A rejected pre-step can claim a message without recording it.
        // An idle transition itself can trigger a wake. Require user input
        // before retrying, or an unavailable provider could loop forever.
        if (status === "idle" && pending?.claimed && !pending.admitted) {
            pending = undefined;
            paused = true;
        }
        void schedule(async function report() {
            if (closed || !mailbox) return;
            await request("status", "--status", status === "idle" ? "listening" : "active");
            if (status === "idle") await deliver();
        });
    });

    ctx.on("session/event", (session, event) => {
        if (closed || !mailbox || session !== owner.session) return;
        if (event.type === "user/message" && event.data.source?.kind === "user") paused = false;
        if (event.type === "tool/call") {
            void schedule(() => request("beforetool", "--tool", event.data.name));
        }
        // Inbox insertion and claim both precede model admission. Neither proves
        // the input reached a step: DSH may still discard it on cancellation.
        if (event.type !== "user/message" || !pending || event.data.id !== pending.id) return;
        pending.admitted = true;
        void schedule(deliver);
    });
}
