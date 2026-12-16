import assert from "node:assert/strict";
import { EventEmitter, once } from "node:events";
import { connect } from "node:net";
import test from "node:test";
import { attach } from "../src/dsh_plugin/hcom.mjs";

function fixture(t) {
    const ctx = new EventEmitter();
    const sent = [];
    const calls = [];
    const agent = {
        session: { id: "primary", header: {} },
        status: "idle",
        inject(message) { sent.push(message); },
        followup(message) { sent.push(message); ctx.emit("delivered"); },
    };
    let unread = [];
    let rejectAck = false;
    let port;
    let dispose;
    ctx.effect = (setup) => { dispose = setup(); };
    ctx.logger = { warn() {} };
    t.after(() => dispose());
    attach(ctx, async (op, ...args) => {
        calls.push([op, ...args]);
        if (op === "start") {
            port = Number(args[args.indexOf("--notify-port") + 1]);
            return { name: "test", bootstrap: "instructions" };
        }
        if (op === "read" && args.includes("--ack")) {
            if (rejectAck) {
                rejectAck = false;
                throw new Error("temporary database error");
            }
            unread = [];
            return { acked_to: Number(args.at(-1)) };
        }
        if (op === "read") return { messages: unread };
        return { ok: true };
    });
    return {
        ctx, agent, sent, calls,
        rejectNextAck() { rejectAck = true; },
        start: (a = agent) => ctx.listeners("agent/created")[0]({ agent: a, source: "startup" }),
        mail: () => { unread = [{ event_id: 19, from: "peer:ABCD", message: "hello", thread: "thread1", intent: "request" }]; },
        async wake() {
            const socket = connect(port, "127.0.0.1");
            await once(socket, "close");
        },
    };
}

test("idle wake delivers once and acknowledges only the admitted message", { timeout: 3000 }, async (t) => {
    const f = fixture(t);
    await f.start();
    assert.equal(f.sent.length, 1);
    f.mail();
    const delivered = once(f.ctx, "delivered");
    await f.wake();
    await delivered;
    await f.wake();
    assert.equal(f.sent.length, 2);
    const message = f.sent[1];
    assert.match(message.content[0].text, /request:thread1 #19.*peer:ABCD.*hello/);
    const admit = (session, data) => f.ctx.emit("session/event", session, { type: "user/message", data });
    admit({}, message);
    admit(f.agent.session, f.sent[0]);
    await new Promise(setImmediate);
    assert.equal(f.calls.some(call => call.includes("--ack")), false);
    admit(f.agent.session, message);
    await new Promise(setImmediate);
    assert.deepEqual(f.calls.filter(call => call.includes("--ack")), [
        ["read", "--name", "test", "--ack", "--up-to", "19"],
    ]);
});

test("a child or second chat cannot take over the first root session", async (t) => {
    const f = fixture(t);
    await f.start({ session: { id: "child", header: { parentSession: "other" } } });
    await f.start();
    await f.start({ session: { id: "other", header: {} } });
    const starts = f.calls.filter(([op]) => op === "start");
    assert.equal(starts.length, 1);
    assert.ok(starts[0].includes("primary"));
    f.ctx.emit("agent/disposed", { agent: f.agent });
    await new Promise(setImmediate);
    assert.equal(f.calls.at(-1)[0], "stop");
});

test("next wake retries only the cursor write after a failed acknowledgement", async (t) => {
    const f = fixture(t);
    f.mail();
    await f.start();
    f.rejectNextAck();
    f.ctx.emit("session/event", f.agent.session, { type: "user/message", data: f.sent[1] });
    await new Promise(setImmediate);
    await f.wake();
    await new Promise(setImmediate);
    assert.equal(f.calls.filter(call => call.includes("--ack")).length, 2);
    assert.equal(f.sent.length, 2);
});

test("a cancelled or rejected message cannot restart itself on a status wake", async (t) => {
    for (const event of ["agent/inbox/claimed", "agent/inbox/discarded"]) {
        const f = fixture(t);
        f.mail();
        await f.start();
        f.ctx.emit(event, { agent: f.agent, message: f.sent[1] });
        f.ctx.emit("agent/status", { agent: f.agent, status: "idle" });
        await f.wake();
        assert.equal(f.sent.length, 2);
        f.ctx.emit("session/event", f.agent.session, { type: "user/message", data: { source: { kind: "user" } } });
        await f.wake();
        assert.equal(f.sent.length, 3);
        assert.notEqual(f.sent[1].id, f.sent[2].id);
        assert.equal(f.calls.some(call => call.includes("--ack")), false);
    }
});

test("mail during work waits for idle and a rejected admission is not acknowledged", async (t) => {
    const f = fixture(t);
    f.agent.status = "running";
    f.mail();
    await f.start();
    assert.equal(f.sent.length, 1);
    f.agent.status = "idle";
    const delivered = once(f.ctx, "delivered");
    f.ctx.emit("agent/status", { agent: f.agent, status: "idle" });
    await delivered;
    f.ctx.emit("agent/disposed", { agent: f.agent });
    await new Promise(setImmediate);
    assert.equal(f.calls.some(call => call.includes("--ack")), false);
});
