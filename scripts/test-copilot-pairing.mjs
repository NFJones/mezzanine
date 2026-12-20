/** Offline tests for the fixed managed-server route helper protocol. */
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import test from "node:test";
import { decodeCopilotPairingRoute, resolveCopilotPairingRoute } from "../crates/mez-harness-adapters/src/copilot_pairing.mjs";
import { selectCopilotStartup } from "../crates/mez-harness-adapters/src/copilot_startup.mjs";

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

test("only a successful not-managed reply allows checking ordinary hints", async () => {
  const root = await mkdtemp("/tmp/mez-cpr-start-");
  try {
    for (const [name, output, exit, expected] of [
      ["ordinary", '{"status":"not-managed"}', 0, "not-managed"],
      ["waiting", '{"status":"waiting"}', 0, "waiting"],
      ["paired", '{"generation":2,"socket":"/fixture/control.sock","status":"paired"}', 0, "paired"],
      ["refused", '{"status":"not-managed"}', 1, undefined],
      ["malformed", '{"status":"not-managed","extra":true}', 0, undefined],
      ["empty", "", 0, undefined],
    ]) {
      const peerHelper = join(root, name);
      await writeFile(peerHelper, `#!/bin/sh\n[ "$#" -eq 1 ] && [ "$1" = copilot-pairing-route ] || exit 2\nprintf '%s\\n' '${output}'\nexit ${exit}\n`, { mode: 0o700 });
      let checks = 0;
      const route = await selectCopilotStartup({ peerHelper, ordinaryConfigured: () => { checks++; return true; } });
      assert.equal(route?.status, expected, name);
      assert.equal(checks, Number(expected === "not-managed"), name);
    }
    assert.equal(await selectCopilotStartup({ peerHelper: join(root, "ordinary"), ordinaryConfigured: () => false }), undefined);
    assert.equal(await selectCopilotStartup({ peerHelper: join(root, "missing"), ordinaryConfigured: () => assert.fail("unavailable helper consulted pane hints") }), undefined);
  } finally { await rm(root, { recursive: true, force: true }); }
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

const nativeOnly = { skip: process.platform !== "linux" || !process.env.MEZ_TEST_PEER_HELPER };
test("native Copilot route stays sticky through a timeout and rehomes after loss", nativeOnly,
  () => qualifyStickyRoute(false));
test("native Copilot route prefers the receipt's original server over a newer server", nativeOnly,
  () => qualifyStickyRoute(true));
test("native Copilot relinker retains a classic callback until its exact durable ACK", nativeOnly,
  () => qualifyStickyRoute(false, true));

test("native Copilot route refuses pane launch markers without a receipt", nativeOnly,
  () => qualifyStickyRoute(false, false, true));

test("native Copilot route refuses a probe with the wrong native birth", nativeOnly,
  () => qualifyStickyRoute(true, false, false, true));

async function qualifyStickyRoute(withReceipt, hook = false, missingReceipt = false, wrongBirth = false) {
  const root = await mkdtemp("/tmp/mez-cpr-");
  const servers = [], connections = new Set(), requests = [];
  const callbacks = [];
  let child, exited;
  try {
    const daemon = join(root, "copilot");
    const fixture = fileURLToPath(new URL("./fixtures/copilot-managed-route.c", import.meta.url));
    await promisify(execFile)("cc", ["-Wall", "-Wextra", "-Werror", "-o", daemon, fixture], { timeout: 10000 });
    const home = join(root, "home"), config = join(home, ".config", "mezzanine");
    const runtime = join(root, `mez-${process.geteuid()}`);
    await mkdir(config, { recursive: true, mode: 0o700 });
    await mkdir(runtime, { mode: 0o700 });
    const length = Buffer.alloc(8);
    length.writeBigUInt64BE(BigInt(Buffer.byteLength(config)));
    const digest = createHash("sha256").update("harness-pairing-root/1").update(length).update(config).digest("hex");
    const created = Math.floor(Date.now() / 1000);
    const stat = await import("node:fs/promises").then(fs => fs.readFile("/proc/self/stat", "utf8"));
    const start = Number(stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19]);
    assert(Number.isSafeInteger(start) && start > 0);
    const original = withReceipt ? {
      protocol: "mezzanine-harness-pairing/1", root: config, runtime_root: runtime,
      token: Buffer.alloc(32, 2).toString("base64url"), original_server: `${process.pid}:${start}:initial:${created}`,
      original_socket: join(runtime, "initial.sock"), session: "initial", window: "@1", pane: "%1",
    } : undefined;
    if (original) {
      const grants = join(config, "harness-pairing", "grants");
      await mkdir(grants, { recursive: true, mode: 0o700 });
      const { runtime_root: _runtime, ...receipt } = original;
      // Isolated probe-only fixture. The real issuing server and admission
      // path are intentionally not simulated by the resolver test.
      assert(Number.isSafeInteger(start) && start > 0);
      await writeFile(join(grants, `${original.token}.json`), JSON.stringify({ ...receipt,
        original_server_pid: process.pid, original_server_start_token: start,
        uid: process.geteuid(), created_at_unix_seconds: created,
      }), { mode: 0o600 });
    }
    const rows = [];
    const instanceFor = (id, started) => `${process.pid}:${start}:${id}:${started}`;
    async function addServer(id, started) {
      const socket = join(runtime, `${id}.sock`);
      const endpoint = { socket, stalled: false };
      const server = createServer(peer => {
        connections.add(peer);
        peer.on("close", () => connections.delete(peer));
        peer.on("error", () => {});
        let frame = Buffer.alloc(0);
        const receive = chunk => {
          frame = Buffer.concat([frame, chunk]);
          const end = frame.indexOf("\r\n\r\n");
          if (end < 0) return;
          const length = Number(/^Content-Length: (\d+)/i.exec(frame.toString())?.[1]);
          if (!length || frame.length < end + 4 + length) return;
          peer.off("data", receive);
          const request = JSON.parse(frame.subarray(end + 4, end + 4 + length));
          if (hook && request.method === "agent/external/copilot-paired-hook") {
            callbacks.push(request);
            const { event_id, external_session_id, pairing_generation } = request.params;
            const body = JSON.stringify({ jsonrpc: "2.0", id: request.id, result: {
              protocol: "copilot-paired-hook/1", durable: true, event_id,
              external_session_id, pairing_generation, server_instance: callbacks.length === 1 ? "wrong-server" : instanceFor(id, started),
            } });
            peer.end(`Content-Length: ${Buffer.byteLength(body)}\r\nContent-Type: application/vnd.mezzanine.control+json; version=1\r\n\r\n${body}`);
            return;
          }
          requests.push(request);
          if (endpoint.stalled) return;
          const body = JSON.stringify({ jsonrpc: "2.0", id: "pairing-probe", result: {
            protocol: "mezzanine-harness-pairing/1",
            server_instance: endpoint.wrongBirth ? `${process.pid}:${start + 1}:${id}:${started}`
              : original && id === original.session ? original.original_server : instanceFor(id, started),
            original_server: original?.original_server ?? id, original_socket: original?.original_socket ?? socket,
            started_at_unix_seconds: started,
            created_at_unix_seconds: original && id === original.session && !endpoint.wrongBirth ? created : started,
            session_id: id, config_root_digest: digest,
          } });
          peer.end(`Content-Length: ${Buffer.byteLength(body)}\r\nContent-Type: application/vnd.mezzanine.control+json; version=1\r\n\r\n${body}`);
        };
        peer.on("data", receive);
      });
      servers.push(server);
      server.listen(socket);
      await once(server, "listening");
      rows.push([2, 2, id, id, "running", socket, started, "", 1, 0, 0, 16, false, "", 80, 24].join("\t"));
      await writeFile(join(runtime, "sessions.tsv"), `${rows.join("\n")}\n`, { mode: 0o600 });
      endpoint.close = () => new Promise(resolve => server.close(resolve));
      return endpoint;
    }
    let first, second;
    if (original) {
      first = await addServer("initial", 10);
      second = await addServer("successor", 20);
      // Same UID, valid metadata, wrong native birth: it is not evidence
      // that the original has disappeared, and must not select the successor.
      first.wrongBirth = wrongBirth;
    }
    child = spawn(daemon, ["--server", "--port", "0", "--managed-server", process.env.MEZ_TEST_PEER_HELPER, home], {
      env: { HOME: home, MEZ_TMPDIR: root, MEZ_TEST_REPEAT_ROUTE: "1",
        ...(original ? { MEZ_PAIRING: JSON.stringify(original) } : {}),
        ...(missingReceipt ? { MEZ_PANE: "%1" } : {}) },
      stdio: ["pipe", "pipe", "inherit"],
    });
    exited = once(child, "close");
    const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    if (missingReceipt) {
      await addServer("initial", 10);
      child.stdin.end("r");
      assert.equal((await lines.next()).done, true, "missing receipt must not produce a route or fallback reply");
      assert.deepEqual(await exited, [1, null]);
      assert.deepEqual(requests, [], "refusal must precede endpoint probes");
      return;
    }
    async function probe() {
      child.stdin.write("r");
      const { value } = await lines.next();
      assert(value, "native route helper did not return a reply");
      return decodeCopilotPairingRoute(`${value}\n`);
    }
    if (wrongBirth) {
      child.stdin.end("r");
      assert.equal((await lines.next()).done, true);
      assert.deepEqual(await exited, [1, null]);
      assert.equal(requests.length, 1, "wrong native identity must not trigger failover");
      return;
    }
    if (hook) {
      child.stdin.write("h");
      assert.equal((await lines.next()).value, "{}");
      const spool = join(config, "harness-pairing", "spool");
      const [entry] = await readdir(spool);
      assert(entry);
      const pending = () => readdir(join(spool, entry)).then(names => names.filter(name => name.endsWith(".json")));
      assert.equal((await pending()).length, 1);
      await addServer("initial", 10);
      const deadline = performance.now() + 5000;
      while ((await pending()).length && performance.now() < deadline) await delay(20);
      assert.deepEqual(await pending(), []);
      assert.equal(callbacks.length, 2);
      assert.deepEqual(callbacks[0], callbacks[1]);
      const { event_id, ...params } = callbacks[0].params;
      assert.match(event_id, /^[a-f0-9]{32}$/);
      assert.deepEqual(params, { timestamp: 42, event: "sessionStart", external_session_id: "fixture",
        session_boundary: "startup", pairing_generation: 1, server_instance: instanceFor("initial", 10) });
      // An idle worker must release its launch marker before a new enqueue.
      const workers = join(config, "harness-pairing", "workers");
      const idleDeadline = performance.now() + 3000;
      while ((await readdir(workers)).length && performance.now() < idleDeadline) await delay(20);
      assert.deepEqual(await readdir(workers), []);
      child.stdin.write("h");
      assert.equal((await lines.next()).value, "{}");
      const restartDeadline = performance.now() + 3000;
      while ((callbacks.length < 3 || (await pending()).length) && performance.now() < restartDeadline) await delay(20);
      assert.equal(callbacks.length, 3);
      assert.notEqual(callbacks[2].params.event_id, event_id);
      assert.deepEqual(await pending(), []);
      child.stdin.end();
      assert.deepEqual(await exited, [0, null]);
      return;
    }
    if (!original) {
      assert.deepEqual(await probe(), { status: "waiting" });
      first = await addServer("initial", 10);
    }
    assert.deepEqual(await probe(), { status: "paired", socket: first.socket, generation: 1 });
    second ??= await addServer("successor", 20);
    assert.deepEqual(await probe(), { status: "paired", socket: first.socket, generation: 1 });
    first.stalled = true;
    assert.deepEqual(await probe(), { status: "waiting" });
    await first.close();
    assert.deepEqual(await probe(), { status: "paired", socket: second.socket, generation: 2 });
    assert.equal(requests.length, 4);
    for (const request of requests) assert.deepEqual(request, {
      jsonrpc: "2.0", id: "pairing-probe", method: "agent/external/pairing-probe",
      params: original ? { launch_token: original.token } : { no_original: true },
    });
    child.stdin.end();
    assert.deepEqual(await exited, [0, null]);
  } finally {
    child?.stdin.end();
    for (const peer of connections) peer.destroy();
    await Promise.all(servers.filter(server => server.listening).map(server => new Promise(resolve => server.close(resolve))));
    if (exited) await exited;
    await rm(root, { recursive: true, force: true });
  }
}
