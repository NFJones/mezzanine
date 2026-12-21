/** Offline tests for the fixed managed-server route helper protocol. */
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { createConnection, createServer } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { DatabaseSync } from "node:sqlite";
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
    // An actual direct child with the same executable but the wrong mode
    // must not be treated as managed or fall back to ordinary routing.
    await assert.rejects(run(daemon, args, {
      ...options, env: { ...options.env, MEZ_TEST_UNSUPPORTED_WRITER: "1" },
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

async function listAgentsAndUsage(socket) {
  const peer = createConnection(socket);
  const deadline = setTimeout(() => peer.destroy(new Error("agent list timed out")), 3000);
  try {
    for (const [id, method, params] of [
      ["init", "control/initialize", {
        client_name: "mez-test", requested_version: 2, requested_role: "primary",
        client: { name: "mez-test", interactive: true, terminal: { columns: 80, rows: 24, term: "xterm-256color" } },
      }],
      ["list", "agent/list", {}],
    ]) {
      const body = JSON.stringify({ jsonrpc: "2.0", id, method, params });
      peer.write(`Content-Length: ${Buffer.byteLength(body)}\r\nContent-Type: application/vnd.mezzanine.control+json; version=1\r\n\r\n${body}`);
    }
    let frame = Buffer.alloc(0);
    let initialized = false;
    for await (const chunk of peer) {
      frame = Buffer.concat([frame, chunk]);
      assert(frame.length <= 64 * 1024, "unexpected fixture reply size");
      while (true) {
        const end = frame.indexOf("\r\n\r\n");
        if (end < 0) break;
        const length = Number(/^Content-Length: (\d+)/im.exec(frame.subarray(0, end).toString())?.[1]);
        assert(Number.isSafeInteger(length) && length > 0);
        if (frame.length < end + 4 + length) break;
        const reply = JSON.parse(frame.subarray(end + 4, end + 4 + length));
        frame = frame.subarray(end + 4 + length);
        if (!initialized) {
          assert.equal(reply.id, "init");
          assert.equal(reply.result?.granted_role, "primary");
          initialized = true;
          continue;
        }
        assert.equal(reply.id, "list");
        assert(Array.isArray(reply.result?.agents));
        assert(Array.isArray(reply.result?.external_token_usage));
        return { agents: reply.result.agents, usage: reply.result.external_token_usage };
      }
    }
    assert.fail("receiver closed before returning agent list");
  } finally {
    clearTimeout(deadline);
    peer.destroy();
  }
}

test("real Mez receivers durably settle and replay a classic callback across handoff", nativeOnly,
  () => qualifyClassicReplay(false));
test("expired classic backlog cannot qualify an intermediate Copilot run", nativeOnly,
  () => qualifyClassicReplay(true));

async function qualifyClassicReplay(reopen) {
  const root = await mkdtemp("/tmp/mez-cpr-");
  const helper = process.env.MEZ_TEST_PEER_HELPER;
  const uid = process.geteuid();
  const home = join(root, "home"), runtime = join(root, `mez-${uid}`);
  const pairing = join(home, ".config", "mezzanine", "harness-pairing");
  const daemon = join(root, "copilot");
  const env = { HOME: home, MEZ_TMPDIR: root, XDG_RUNTIME_DIR: root, SHELL: "/bin/sh", TERM: "xterm-256color" };
  let child, childExit, server, serverExit;
  function startDaemon() {
    child = spawn(daemon, ["--server", "--port", "0", "--managed-server", helper, home], {
      env: { ...env, MEZ_TEST_REPEAT_ROUTE: "1" }, stdio: ["pipe", "pipe", "inherit"],
    });
    childExit = once(child, "close");
    return createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  }
  function serve(name) {
    server = spawn(helper, ["-S", join(runtime, `${name}.sock`), "serve", "--no-aux-sockets"], {
      env, stdio: ["ignore", "ignore", "inherit"],
    });
    serverExit = once(server, "close");
  }
  try {
    await mkdir(join(home, ".config", "mezzanine"), { recursive: true, mode: 0o700 });
    await mkdir(runtime, { mode: 0o700 });
    const fixture = fileURLToPath(new URL("./fixtures/copilot-managed-route.c", import.meta.url));
    await promisify(execFile)("cc", ["-Wall", "-Wextra", "-Werror", "-o", daemon, fixture], { timeout: 10000 });
    const lines = startDaemon();
    child.stdin.write("h");
    assert.equal((await lines.next()).value, "{}");
    if (reopen) {
      child.stdin.write("es");
      assert.equal((await lines.next()).value, "{}");
      assert.equal((await lines.next()).value, "{}");
    }
    const spool = join(pairing, "spool");
    const [owner] = await readdir(spool);
    const spoolDir = join(spool, owner);
    const pending = () => readdir(spoolDir).then(names => names.filter(name => name.endsWith(".json")));
    const [entry] = await pending();
    const pendingPath = join(spoolDir, entry);
    const bytes = await readFile(pendingPath, "utf8");
    const payload = JSON.parse(bytes);
    assert.equal(payload.external_session_id, "fixture");

    // Wait for the real worker to exhaust its bounded no-server window.
    const workers = join(pairing, "workers");
    const marker = (await readFile(join(workers, `${owner}.lock`), "utf8")).trim();
    const identity = /^([1-9]\d*):([1-9]\d*)$/.exec(marker);
    assert(identity, "the first relinker must have a native identity");
    const [, workerPid, workerBirth] = identity;
    async function originalWorkerExited() {
      const status = await readFile(`/proc/${workerPid}/stat`, "utf8").catch(error => {
        if (error.code === "ENOENT") return null;
        throw error;
      });
      if (status === null) return true;
      const fields = status.slice(status.lastIndexOf(")") + 1).trim().split(/\s+/);
      assert(fields[19], "native worker stat must contain a birth token");
      return fields[19] !== workerBirth || ["Z", "X"].includes(fields[0]);
    }
    const diagnostic = join(pairing, "diagnostics", `${owner}.txt`);
    const readDiagnostic = () => readFile(diagnostic, "utf8").catch(error => {
      if (error.code === "ENOENT") return "";
      throw error;
    });
    const exhausted = "spool-delivery-window-exhausted";
    const waitDeadline = performance.now() + 20000;
    while (!(await readDiagnostic()).includes(exhausted) && performance.now() < waitDeadline) await delay(50);
    assert((await readDiagnostic()).split("\n").includes(exhausted));
    while (!await originalWorkerExited() && performance.now() < waitDeadline) await delay(20);
    assert(await originalWorkerExited(), "the initial relinker must have exited");
    assert.equal((await pending()).length, reopen ? 3 : 1);
    assert.equal(await readFile(pendingPath, "utf8"), bytes);

    async function waitForReceipt() {
      const deadline = performance.now() + 8000;
      while ((await pending()).length && server.exitCode === null && performance.now() < deadline) await delay(20);
      assert.equal(server.exitCode, null, "the real receiver exited during delivery");
      assert.deepEqual(await pending(), [], "the real receiver did not acknowledge the queued callback");
    }
    serve("classic");
    // A live extension only polls its route. No new hook or explicit worker
    // command may revive the original Start once a receiver becomes eligible.
    child.stdin.write("x");
    const socket = join(runtime, "classic.sock");
    const probeDeadline = performance.now() + 8000;
    while ((await pending()).length && performance.now() < probeDeadline) {
      assert.equal(server.exitCode, null);
      child.stdin.write("@route\n");
      const reply = await lines.next();
      assert(!reply.done, "the route probe must return a reply");
      const route = decodeCopilotPairingRoute(`${reply.value}\n`);
      assert(route?.status === "waiting" || (route?.status === "paired"
        && route.socket === socket && route.generation === 1));
      if (reopen && route.status === "paired" && (await pending()).length === 2) {
        const attach = JSON.stringify({ jsonrpc: "2.0", id: "intermediate", method: "agent/external/copilot-paired-attach",
          params: { pairing_generation: 1, external_session_id: "fixture" } });
        child.stdin.write(`${socket}\n${attach}\n`);
        const response = JSON.parse((await lines.next()).value);
        assert.equal(response.id, "intermediate");
        assert.equal(response.result, undefined);
        assert.equal(response.error?.message, "Copilot classic lifecycle settlement pending");
        child.intermediateChecked = true;
      }
      await delay(50);
    }
    await waitForReceipt();
    assert((await readDiagnostic()).split("\n").includes(exhausted));
    const stateDir = join(pairing, "state");
    const lifecycleFiles = () => readdir(stateDir).then(names => names.filter(name => name.startsWith(`${owner}-copilot-`)));
    const files = await lifecycleFiles();
    assert.equal(files.length, 1);
    const lifecyclePath = join(stateDir, files[0]);
    const state = JSON.parse(await readFile(lifecyclePath, "utf8"));
    assert.equal((await stat(lifecyclePath)).mode & 0o777, 0o600);
    assert.equal(state.pairing_generation, 1);
    if (reopen) {
      assert(child.intermediateChecked, "the observer must attempt to attach with a newer boundary still queued");
      assert.equal(state.sessions.fixture.run, 2);
      assert.equal(state.sessions.fixture.phase, "ready");
      assert.deepEqual(state.receipts.map(event => event.event), ["sessionStart", "sessionEnd", "sessionStart"]);
      const attach = JSON.stringify({ jsonrpc: "2.0", id: "retired", method: "agent/external/copilot-paired-attach",
        params: { pairing_generation: 1, external_session_id: "fixture" } });
      // An inaccessible spool is not proof that the lifecycle FIFO is empty.
      const savedSpool = join(pairing, "saved-spool");
      await rename(spool, savedSpool);
      try {
        await writeFile(spool, "fixture obstruction", { flag: "wx", mode: 0o600 });
        child.stdin.write(`${socket}\n${attach}\n`);
        const blocked = JSON.parse((await lines.next()).value);
        assert.equal(blocked.id, "retired");
        assert.equal(blocked.result, undefined);
        assert.equal(blocked.error?.message, "pairing spool unavailable");
      } finally {
        await rm(spool, { force: true });
        await rename(savedSpool, spool);
      }
      child.stdin.write(`${socket}\n${attach}\n`);
      const response = JSON.parse((await lines.next()).value);
      assert.equal(response.id, "retired");
      assert.deepEqual(response.result, { observer_retired: true, pairing_generation: 1 });
      assert((await readDiagnostic()).split("\n").includes("observer-run-boundary-gap"));
      const projection = await listAgentsAndUsage(socket);
      assert(!projection.agents.some(agent => agent.harness === "copilot"));
      assert.deepEqual(projection.usage, []);
      child.stdin.write("-\n");
      assert.equal((await lines.next()).value, "writer-exited");
      child.stdin.end();
      assert.deepEqual(await childExit, [0, null]);
      return;
    }
    assert.deepEqual(state.sessions, { fixture: { phase: "ready", timestamp: 42, run: 1 } });
    assert.deepEqual(state.receipts, [payload]);

    // Recreate the exact sender-side state of a reply lost after commit.
    // Do not fire the vendor hook again: that would mint a distinct event ID.
    // The route probe must not launch a worker or claim its launch marker.
    assert.deepEqual(await readdir(workers), [`${owner}.lock`]);
    assert.equal((await readFile(join(workers, `${owner}.lock`), "utf8")).trim(), marker);
    child.stdin.write("-\n");
    assert.equal((await lines.next()).value, "writer-exited");
    server.kill();
    await serverExit;
    // A corrupt lifecycle record in otherwise healthy pairing storage must
    // not be treated as empty or allow an ACK to retire the original event.
    const committed = await readFile(lifecyclePath, "utf8");
    const invalid = "{}";
    await writeFile(lifecyclePath, invalid);
    await writeFile(pendingPath, bytes, { mode: 0o600, flag: "wx" });
    serve("successor");
    child.stdin.write("w");
    const routePath = join(stateDir, `${owner}.json`);
    const routeGeneration = async () => JSON.parse(await readFile(routePath, "utf8")).generation;
    const routeDeadline = performance.now() + 5000;
    while (await routeGeneration() === 1 && performance.now() < routeDeadline) await delay(20);
    assert.equal(await routeGeneration(), 2);
    const successorSocket = join(runtime, "successor.sock");
    const baseline = await listAgentsAndUsage(successorSocket);
    assert(baseline.agents.every(agent => agent.harness === undefined));
    assert.deepEqual(baseline.usage, []);
    // Allow a full local delivery attempt before unblocking the worker.
    await delay(1000);
    assert.deepEqual(await pending(), [entry]);
    assert.equal(await readFile(lifecyclePath, "utf8"), invalid);
    const recovered = `${lifecyclePath}.recover`;
    await writeFile(recovered, committed, { mode: 0o600, flag: "wx" });
    await rename(recovered, lifecyclePath);
    await waitForReceipt();
    assert.deepEqual(await lifecycleFiles(), files);
    assert.deepEqual(JSON.parse(await readFile(lifecyclePath, "utf8")), { ...state, pairing_generation: 2 });
    assert.deepEqual(await listAgentsAndUsage(successorSocket), baseline);
    // A different event ID at the same timestamp is a gap, not a positive
    // ACK. It must not strand the following qualified end callback.
    child.stdin.write("he");
    assert.equal((await lines.next()).value, "{}");
    assert.equal((await lines.next()).value, "{}");
    await waitForReceipt();
    const settled = JSON.parse(await readFile(lifecyclePath, "utf8"));
    assert.deepEqual(Object.keys(settled.sessions), ["fixture"]);
    const { end_fence: fence, ...lifecycle } = settled.sessions.fixture;
    assert.deepEqual(lifecycle, { phase: "ended", timestamp: 43, run: 1 });
    assert(Number.isSafeInteger(fence?.tick) && fence.tick > 0);
    assert.equal(settled.gaps.length, 1);
    assert.equal(settled.gaps[0].event, "sessionStart");
    assert.equal(settled.gaps[0].timestamp, 42);
    assert.notEqual(settled.gaps[0].event_id, payload.event_id);
    assert.deepEqual(settled.receipts.map(event => event.event), ["sessionStart", "sessionEnd"]);
    assert.deepEqual(await listAgentsAndUsage(successorSocket), baseline);
    child.stdin.end();
    assert.deepEqual(await childExit, [0, null]);

    // The previous relinker finished while its daemon was still alive. A
    // new incarnation must reclaim that old state without inheriting its run.
    const nextLines = startDaemon();
    child.stdin.write("h");
    assert.equal((await nextLines.next()).value, "{}");
    const nextPrefix = `${uid}-${child.pid}-`;
    const cleanupDeadline = performance.now() + 5000;
    let nextState;
    while (performance.now() < cleanupDeadline) {
      nextState = (await readdir(stateDir)).find(name => name.startsWith(nextPrefix) && name.includes("-copilot-"));
      if (nextState) break;
      await delay(20);
    }
    assert(nextState, "the replacement daemon did not settle its own callback");
    assert.deepEqual(await lifecycleFiles(), [], "the old incarnation's lifecycle file was not reclaimed");
    const next = JSON.parse(await readFile(join(stateDir, nextState), "utf8"));
    assert.equal(next.pairing_generation, 1);
    assert.deepEqual(next.sessions, state.sessions);
    assert.notEqual(next.receipts[0].event_id, payload.event_id);
    child.stdin.end();
    assert.deepEqual(await childExit, [0, null]);
  } finally {
    child?.stdin.end();
    server?.kill();
    await Promise.all([childExit, serverExit]);
    await rm(root, { recursive: true, force: true });
  }
}

test("native managed Copilot writer settles a single unattributed call across handoff", nativeOnly, async () => {
  const root = await mkdtemp("/tmp/mez-cpr-");
  const helper = process.env.MEZ_TEST_PEER_HELPER;
  const uid = process.geteuid();
  const home = join(root, "home"), runtime = join(root, `mez-${uid}`);
  const config = join(home, ".config", "mezzanine");
  const stateDirectory = join(config, "harness-pairing", "state");
  const daemon = join(root, "copilot");
  const fixture = fileURLToPath(new URL("./fixtures/copilot-managed-route.c", import.meta.url));
  const env = { HOME: home, MEZ_TMPDIR: root, XDG_RUNTIME_DIR: root, SHELL: "/bin/sh", TERM: "xterm-256color" };
  const receivers = [];
  let child, childExit;
  function serve(name) {
    const socket = join(runtime, `${name}.sock`);
    const process = spawn(helper, ["-S", socket, "serve", "--no-aux-sockets"], {
      env, stdio: ["ignore", "ignore", "inherit"],
    });
    const receiver = { socket, process, exit: once(process, "close") };
    receivers.push(receiver);
    return receiver;
  }
  async function awaitClassicEndOrStart(pid, phase) {
    for (let attempt = 0; attempt < 200; attempt++) {
      const files = await readdir(stateDirectory).catch(error => {
        if (error.code === "ENOENT") return [];
        throw error;
      });
      const record = files.find(name => name.startsWith(`${uid}-${pid}-`)
        && /-copilot-[0-9a-f-]+\.json$/.test(name));
      if (record) {
        const value = JSON.parse(await readFile(join(stateDirectory, record), "utf8"));
        if (value.sessions.fixture?.phase === phase) return;
      }
      await delay(25);
    }
    assert.fail(`managed classic session did not reach ${phase}`);
  }
  try {
    await mkdir(config, { recursive: true, mode: 0o700 });
    await mkdir(runtime, { mode: 0o700 });
    await promisify(execFile)("cc", ["-Wall", "-Wextra", "-Werror", "-o", daemon, fixture], { timeout: 10000 });
    const original = serve("original");
    child = spawn(daemon, ["--server", "--port", "0", "--managed-server", helper, home], {
      env: { ...env, MEZ_TEST_REPEAT_ROUTE: "1" }, stdio: ["pipe", "pipe", "inherit"],
    });
    childExit = once(child, "close");
    const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const line = async () => {
      const result = await lines.next();
      assert(!result.done, "native managed fixture exited prematurely");
      return result.value;
    };
    let next = 0;
    async function send(receiver, generation, action, fields = {}, discardReply = false) {
      const id = `fixture-${next++}`;
      const body = JSON.stringify({ jsonrpc: "2.0", id, method: `agent/external/copilot-paired-${action}`,
        params: { pairing_generation: generation, external_session_id: "fixture", ...fields } });
      child.stdin.write(`${discardReply ? "!" : ""}${receiver.socket}\n${body}\n`);
      if (discardReply) {
        assert.equal(await line(), "reply-discarded");
        return;
      }
      const reply = JSON.parse(await line());
      assert.equal(reply.id, id);
      if (reply.result) assert.equal(reply.result.pairing_generation, generation);
      return reply;
    }
    async function attach(receiver, generation) {
      const reply = await send(receiver, generation, "attach");
      assert.equal(reply.result?.observer_instance, "copilot-managed-hooks-1", JSON.stringify(reply.error));
      return reply.result;
    }
    const selectors = receipt => ({ generation: receipt.generation,
      observer_epoch: receipt.observer_epoch, observer_witness: receipt.observer_witness,
      observer_id: "a".repeat(64) });
    const terminal = { call_id: "b".repeat(64), model: "fixture", counters: { input_tokens: 10, output_tokens: 4 } };
    child.stdin.write("h");
    assert.equal(await line(), "{}");
    await awaitClassicEndOrStart(child.pid, "ready");
    child.stdin.write("y");
    assert.equal((await send(original, 1, "attach")).error?.code, -32002);
    child.stdin.write("-\n");
    assert.equal(await line(), "writer-exited");
    child.stdin.write("x");
    assert((await send(original, 1, "attach", { external_session_id: "another-session" })).error);
    const first = await attach(original, 1);
    assert((await send(original, 1, "terminal", { ...selectors(first), ...terminal })).error);
    assert(!(await listAgentsAndUsage(original.socket)).agents.some(agent => agent.harness === "copilot"));
    const firstPulse = await send(original, 1, "pulse", { ...selectors(first), sequence: 1 });
    assert.equal(firstPulse.result?.observed, true, JSON.stringify(firstPulse.error));
    const row = (await listAgentsAndUsage(original.socket)).agents.find(agent => agent.agent_id === first.agent_id);
    assert.equal(row?.source_scope, "server");
    assert.equal(row.pane_id, null);
    assert.deepEqual(row.controls, []);
    await send(original, 1, "terminal", { ...selectors(first), ...terminal }, true);
    // Observe the transaction from an independent reader. The writer never
    // received an ACK and must carry the same payload into the next route.
    const db = new DatabaseSync(join(config, "token-usage.sqlite"), { readOnly: true });
    let checkpoint;
    try {
      const query = db.prepare(`SELECT s.revision FROM external_copilot_calls c
        JOIN external_usage_streams s ON s.id = c.stream_id`);
      for (let attempt = 0; attempt < 200; attempt++) {
        checkpoint = query.get();
        if (checkpoint) break;
        await delay(25);
      }
    } finally { db.close(); }
    assert(checkpoint, "terminal transaction must commit even when its reply is lost");

    child.stdin.write("-\n");
    assert.equal(await line(), "writer-exited");
    original.process.kill();
    await original.exit;
    const successor = serve("successor");
    child.stdin.write("r");
    const route = decodeCopilotPairingRoute(`${await line()}\n`);
    // Starting a receiver is asynchronous; the first probe may still wait.
    if (route?.status !== "paired") {
      for (let attempt = 0; attempt < 100; attempt++) {
        await delay(25);
        child.stdin.write("r");
        const selected = decodeCopilotPairingRoute(`${await line()}\n`);
        if (selected?.socket === successor.socket && selected.generation === 2) break;
      }
    } else assert.deepEqual(route, { status: "paired", socket: successor.socket, generation: 2 });
    child.stdin.write("x");
    assert((await send(successor, 1, "attach")).error);
    const rehomed = await attach(successor, 2);
    assert.equal(rehomed.agent_id, first.agent_id);
    assert(rehomed.observer_epoch > first.observer_epoch);
    assert((await send(successor, 2, "pulse", { ...selectors(first), sequence: 1 })).error);
    assert.equal((await send(successor, 2, "pulse", { ...selectors(rehomed), sequence: 1 })).result?.observed, true);
    const replay = await send(successor, 2, "terminal", { ...selectors(rehomed), ...terminal });
    assert.deepEqual(replay.result, { accepted: true, durable: true, pairing_generation: 2, applied: false,
      revision: checkpoint.revision, coverage: { source: "terminal-observation-external-reported",
        origin: "unattributed", reasoning_known: false } });
    const gap = await send(successor, 2, "usage-gap", { ...selectors(rehomed), reason: "observer-lost" });
    assert.equal(gap.result?.observed, true);
    const projected = await listAgentsAndUsage(successor.socket);
    const successorRow = projected.agents.find(agent => agent.agent_id === first.agent_id);
    assert.equal(successorRow?.pairing_state, "rehomed");
    assert.equal(successorRow.usage_gap, "observer-lost");
    assert.deepEqual(projected.usage.map(({ harness, model, input_tokens, output_tokens }) =>
      ({ harness, model, input_tokens, output_tokens })), [
      { harness: "copilot", model: "fixture", input_tokens: 10, output_tokens: 4 },
    ]);

    const database = new DatabaseSync(join(config, "token-usage.sqlite"), { readOnly: true });
    try {
      assert.equal(database.prepare("SELECT count(*) AS n FROM external_copilot_calls").get().n, 1);
      assert.deepEqual(database.prepare("SELECT input_tokens, output_tokens, project_id FROM token_usage_events").all()
        .map(row => ({ ...row })), [{ input_tokens: 10, output_tokens: 4, project_id: null }]);
    } finally { database.close(); }

    child.stdin.write("@end\n");
    assert.equal(await line(), "{}");
    await awaitClassicEndOrStart(child.pid, "ended");
    const retired = { observer_retired: true, pairing_generation: 2 };
    assert.deepEqual((await send(successor, 2, "attach")).result, retired);
    assert.deepEqual((await send(successor, 2, "pulse", { ...selectors(rehomed), sequence: 2 })).result, retired);
    assert(!(await listAgentsAndUsage(successor.socket)).agents.some(agent => agent.agent_id === first.agent_id));
    child.stdin.write("-\n");
    assert.equal(await line(), "writer-exited");
    child.stdin.write("x");
    const pendingStart = await send(successor, 2, "attach");
    assert.equal(pendingStart.result, undefined);
    assert.equal(pendingStart.error?.code, -32004);
    assert.equal(pendingStart.error?.message, "Copilot classic session not yet observed");
    assert(!(await listAgentsAndUsage(successor.socket)).agents.some(agent => agent.agent_id === first.agent_id));
    child.stdin.write("@reopen\n");
    assert.equal(await line(), "{}");
    await awaitClassicEndOrStart(child.pid, "ready");
    const reopened = await attach(successor, 2);
    assert.equal(reopened.agent_id, first.agent_id);
    assert.equal(reopened.run_id, rehomed.run_id + 1);
    assert.equal((await send(successor, 2, "pulse", { ...selectors(reopened), sequence: 1 })).result?.observed, true);
    const reopenedRow = (await listAgentsAndUsage(successor.socket)).agents.find(agent => agent.agent_id === first.agent_id);
    assert.equal(reopenedRow?.generation, reopened.run_id);
    assert.equal(reopenedRow?.usage_gap, null);
    child.stdin.write("-\n");
    assert.equal(await line(), "writer-exited");
    child.stdin.end();
    assert.deepEqual(await childExit, [0, null]);
  } finally {
    child?.stdin.end();
    for (const receiver of receivers) receiver.process.kill();
    await Promise.all([childExit, ...receivers.map(receiver => receiver.exit)]);
    await rm(root, { recursive: true, force: true });
  }
});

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
