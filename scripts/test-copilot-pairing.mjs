/** Offline tests for the fixed managed-server route helper protocol. */
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readdir, rm } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import test from "node:test";
import { decodeCopilotPairingRoute, resolveCopilotPairingRoute } from "../crates/mez-harness-adapters/src/copilot_pairing.mjs";

test("Copilot route replies are exact immutable routing hints", () => {
  for (const status of ["waiting", "not-managed"]) {
    const reply = decodeCopilotPairingRoute(`{"status":"${status}"}\n`);
    assert.deepEqual(reply, { status });
    assert(Object.isFrozen(reply));
  }
  const reply = decodeCopilotPairingRoute('{"generation":2,"socket":"/tmp/mez/control.sock","status":"paired"}\n');
  assert.deepEqual(reply, { status: "paired", socket: "/tmp/mez/control.sock", generation: 2 });
  assert(Object.isFrozen(reply));
});

test("Copilot route replies reject malformed, private, and ambiguous fields", () => {
  for (const raw of [
    '{"status":"waiting"}\n\n',
    '{"status":"not-managed","token":"PRIVATE"}\n',
    '{"generation":2,"generation":3,"socket":"/tmp/mez.sock","status":"paired"}\n',
    '{"generation":0,"socket":"/tmp/mez.sock","status":"paired"}\n',
    '{"generation":9007199254740992,"socket":"/tmp/mez.sock","status":"paired"}\n',
    '{"generation":2,"socket":"relative.sock","status":"paired"}\n',
    '{"generation":2,"socket":"/tmp/mez\\u0000.sock","status":"paired"}\n',
    '{"generation":2,"socket":"/tmp/mez.sock","status":"paired"}\n{}\n',
    `{"generation":2,"socket":"/${"a".repeat(4096)}","status":"paired"}\n`,
  ]) assert.equal(decodeCopilotPairingRoute(raw), undefined, raw.slice(0, 100));
});

test("Copilot resolver does not launch a cancelled or unqualified helper", async () => {
  assert.equal(await resolveCopilotPairingRoute("relative"), undefined);
  assert.equal(await resolveCopilotPairingRoute(process.execPath, AbortSignal.abort()), undefined);
});

test("fixed native resolver remains neutral outside managed ancestry", {
  skip: !process.env.MEZ_TEST_PEER_HELPER,
}, async () => {
  assert.deepEqual(await resolveCopilotPairingRoute(process.env.MEZ_TEST_PEER_HELPER), { status: "not-managed" });
});

test("native managed server waits in its own startup namespace", {
  skip: process.platform !== "linux" || !process.env.MEZ_TEST_PEER_HELPER,
}, async () => {
  const root = await mkdtemp("/tmp/mez-cpr-");
  try {
    const run = promisify(execFile);
    const daemon = join(root, "copilot");
    const fixture = fileURLToPath(new URL("./fixtures/copilot-managed-route.c", import.meta.url));
    await run("cc", ["-Wall", "-Wextra", "-Werror", "-o", daemon, fixture], { timeout: 10000 });
    const home = join(root, "daemon-home");
    const other = join(root, "helper-home");
    const config = join(home, ".config", "mezzanine");
    await mkdir(config, { recursive: true, mode: 0o700 });
    await mkdir(other, { mode: 0o700 });
    const args = ["--server", "--port", "0", "--managed-server", process.env.MEZ_TEST_PEER_HELPER, other];
    const options = { env: { HOME: home, MEZ_TMPDIR: root }, timeout: 10000, maxBuffer: 8448 };
    const association = JSON.stringify({
      protocol: "mezzanine-harness-pairing/1", root: config, runtime_root: root,
      token: Buffer.alloc(32, 1).toString("base64url"), original_server: "fixture-server",
      original_socket: join(root, "control.sock"), session: "fixture", window: "@1", pane: "%1",
    });
    await assert.rejects(run(daemon, args, {
      ...options, env: { ...options.env, MEZ_TEST_FORGED_ASSOCIATION: association },
    }), { code: 1, stdout: "", stderr: "" });
    assert.deepEqual(await readdir(config), [], "refusal must not publish pairing state");
    const { stdout, stderr } = await run(daemon, args, options);
    assert.equal(stderr, "");
    assert.deepEqual(decodeCopilotPairingRoute(stdout), { status: "waiting" });
    assert.equal((await readdir(join(config, "harness-pairing", "state"))).length, 1);
    assert.deepEqual(await readdir(other), []);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
