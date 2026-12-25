import { test } from "node:test";
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const wait = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

// Copilot accepts a prompt it cannot start (e.g. the model is not available),
// drops it without a user.message and reports idle again.
test("a prompt Copilot drops is resent with a growing delay, not in a loop", async () => {
	const dir = mkdtempSync(join(tmpdir(), "hcom-copilot-ext-"));
	const previous = { dir: process.env.HCOM_DIR, id: process.env.HCOM_PROCESS_ID };
	process.env.HCOM_DIR = dir;
	process.env.HCOM_PROCESS_ID = "test";
	const events = new EventEmitter();
	const sends: number[] = [];
	(globalThis as any).copilotSession = {
		sessionId: "s1",
		on: (name: string, handler: (event: any) => void) => events.on(name, handler),
		log: async () => {},
		rpc: { queue: { pendingItems: async () => ({ items: [] }) } },
		send: async () => {
			sends.push(Date.now());
			setTimeout(() => events.emit("session.idle", {}), 20);
			return `m${sends.length}`;
		},
	};
	try {
		const hcom = join(dir, "hcom.mjs");
		writeFileSync(hcom, `console.log(JSON.stringify(process.argv[2] === "copilot-ext-poll"
			? { name: "test", text: "<hcom>hi</hcom>", event_id: 1, count: 1 } : { name: "test" }));`);
		const source = readFileSync(new URL("../src/copilot_plugin/extension.mjs", import.meta.url), "utf8")
			.replace('import { joinSession } from "@github/copilot-sdk/extension";', "const joinSession = async () => globalThis.copilotSession;")
			.replace("__HCOM_PREFIX__", JSON.stringify([process.execPath, hcom]))
			.replace("server.listen(0", "server.unref().listen(0")
			.replace("RETRY_BASE_MS = 5_000", "RETRY_BASE_MS = 2_000");
		const extension = join(dir, "extension.mjs");
		writeFileSync(extension, source);
		await import(pathToFileURL(extension).href);

		// Dropped after about 1 s, so the first resend is due at about 3 s and the next one 5 s later.
		await wait(6_500);
		assert.equal(sends.length, 2);
		assert.ok(sends[1] - sends[0] >= 2_900, `resent after ${sends[1] - sends[0]} ms`);
	} finally {
		delete (globalThis as any).copilotSession;
		if (previous.dir === undefined) delete process.env.HCOM_DIR; else process.env.HCOM_DIR = previous.dir;
		if (previous.id === undefined) delete process.env.HCOM_PROCESS_ID; else process.env.HCOM_PROCESS_ID = previous.id;
		rmSync(dir, { recursive: true, force: true });
	}
});
