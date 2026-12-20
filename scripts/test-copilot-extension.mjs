/** Offline fixed-method Unix transport tests. Synthetic replies exercise the
 * installed source's bounds and public-selector parsing; they do not prove
 * native authority, vendor loading, health or accounting. Rust native tests
 * separately supply real writer/creator/root evidence. No provider is used.
 */
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createServer } from "node:net";
import { chmod, copyFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import test from "node:test";
import { promisify } from "node:util";
import { attachCopilotObserver, pulseCopilotObserver, reportCopilotTerminal, reportCopilotUsageGap, copilotRoutingConfigured, managedCopilotTransport } from "../crates/mez-harness-adapters/src/copilot_extension.mjs";

const type = "application/vnd.mezzanine.control+json; version=1";
const peerHelper = process.env.MEZ_TEST_PEER_HELPER;
assert(peerHelper?.startsWith("/"), "explicit built MEZ_TEST_PEER_HELPER path required for native peer check");
const receipt = () => ({ jsonrpc: "2.0", id: "copilot-attach", result: {
  protocol: "external-agent/1", registered: true, controls: [], agent_id: "agent-a",
  generation: 1, observer_witness: "a".repeat(64), run_id: 2, observer_epoch: 1,
  observer_instance: "copilot-local-hooks-1", external_session_id: "session-a",
  usage: "unavailable-source-continuity", observer_transport: "unavailable-curated-freshness",
  expires_at_unix_seconds: 123, lease_seconds: 60,
} });
const frame = raw => `Content-Length: ${Buffer.byteLength(raw)}\r\nContent-Type: ${type}\r\n\r\n${raw}`;

/** Serve one synthetic response only after receiving the entire real request.
 * Always close owned sockets/server/tree, including failed assertions.
 */
async function exchange(reply, check = () => {}, fragmented = false, helper = peerHelper, expectedRequests = 1, operation = "attach") {
  const directory = await mkdtemp("/tmp/mez-copilot-transport-");
  const path = join(directory, "control.sock");
  const sockets = new Set();
  let requests = 0;
  let failure;
  const server = createServer(socket => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
    socket.on("error", () => {});
    let bytes = Buffer.alloc(0);
    socket.on("data", chunk => {
      bytes = Buffer.concat([bytes, chunk]);
      const end = bytes.indexOf("\r\n\r\n");
      if (end < 0) return;
      const length = Number(/Content-Length: ([0-9]+)/.exec(bytes.toString())[1]);
      if (bytes.length < end + 4 + length) return;
      requests++;
      try {
        assert.equal(bytes.subarray(0, end).toString(), `Content-Length: ${length}\r\nContent-Type: ${type}`);
        assert.equal(bytes.length, end + 4 + length);
        const request = JSON.parse(bytes.subarray(end + 4).toString());
        check(request);
        const response = typeof reply === "function" ? reply(request) : reply;
        if (response === null) return;
        if (fragmented) {
          socket.write(response.slice(0, 7));
          setImmediate(() => socket.end(response.slice(7)));
        } else socket.end(response);
      } catch (error) { failure = error; socket.destroy(); }
    });
  });
  try {
    await new Promise((resolve, reject) => { server.once("error", reject); server.listen(path, resolve); });
    await chmod(path, 0o600);
    const options = { mez: `${path}\x1fPRIVATE-UNUSED-DISCOVERY`, pane: "%1", session: "session-a", peerHelper: helper };
    const original = { external_session_id: "session-a", generation: 1, observer_witness: "a".repeat(64), run_id: 2, observer_epoch: 1, agent_id: "agent-a" };
    const result = typeof operation === "function" ? await operation(options, original, path)
      : operation === "pulse" ? await pulseCopilotObserver(options, original, "b".repeat(64), 1)
      : await attachCopilotObserver(options);
    if (failure) throw failure;
    assert.equal(requests, expectedRequests, "attachment must not retry or write before native peer qualification");
    return result;
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise(resolve => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  }
}

/** Exactly the fixed attachment method and inert selectors cross the wire.
 * Fragmented replies must preserve one immutable original public selector set.
 */
test("Copilot extension attaches with one fixed content-free frame", async () => {
  const result = await exchange(frame(JSON.stringify(receipt())), request => {
    assert.deepEqual(request, { jsonrpc: "2.0", id: "copilot-attach",
      method: "agent/external/copilot-attach", params: { pane_id: "%1", external_session_id: "session-a" } });
    assert(!JSON.stringify(request).includes("PRIVATE"));
  }, true);
  assert.deepEqual(result, { external_session_id: "session-a", generation: 1,
    observer_witness: "a".repeat(64), run_id: 2, observer_epoch: 1, agent_id: "agent-a" });
  assert(Object.isFrozen(result));
});

test("candidate entry joins a managed session without pane hints and pulses before sending queued usage", async () => {
  const calls = [];
  const generation = 7;
  const reply = request => {
    const id = request.id;
    let result;
    switch (id) {
      case "copilot-paired-attach":
        result = { ...receipt().result, observer_instance: "copilot-managed-hooks-1" };
        break;
      case "copilot-paired-pulse":
        result = { observed: true, sequence: 1, changed: true };
        break;
      case "copilot-paired-terminal":
        result = { accepted: true, durable: true, applied: true, revision: 1,
          coverage: { source: "terminal-observation-external-reported", origin: "unattributed", reasoning_known: false } };
        break;
      default: assert.fail("unexpected observer operation");
    }
    return frame(JSON.stringify({ jsonrpc: "2.0", id, result: { pairing_generation: generation, ...result } }));
  };
  await exchange(reply, request => {
    assert.equal(request.method, `agent/external/${request.id}`);
    assert.equal(request.params.external_session_id, "session-a");
    assert.equal(request.params.pairing_generation, generation);
    assert(!Object.hasOwn(request.params, "pane_id"));
    assert(!JSON.stringify(request).includes("PRIVATE"));
    calls.push(request);
  }, false, peerHelper, 3, async (_options, _original, socket) => {
    const root = await mkdtemp("/tmp/mez-copilot-entry-");
    try {
      const sdk = join(root, "node_modules/@github/copilot-sdk");
      await mkdir(sdk, { recursive: true });
      await writeFile(join(sdk, "package.json"), JSON.stringify({ type: "module", exports: { "./extension": "./extension.mjs" } }));
      await writeFile(join(sdk, "extension.mjs"), `export async function joinSession() {
        return { sessionId: "session-a", on(name, callback) {
          if (name !== "assistant.usage") return;
          const data = { accounting: { sourceSessionId: "source-a", usageId: "usage-a", sequence: 1 },
            model: "fixture-model", inputTokens: 10, outputTokens: 4, prompt: "PRIVATE" };
          callback({ type: "assistant.usage", data });
          data.inputTokens = 100;
        } };
      }`);
      const source = new URL("../crates/mez-harness-adapters/src/", import.meta.url);
      for (const member of ["entry", "extension", "lifetime", "managed", "pairing", "startup", "usage"]) {
        const name = `copilot_${member}.mjs`;
        await copyFile(new URL(name, source), join(root, name));
      }
      // Simulate only resolver output here. Delegate connected-FD verification
      // to the genuine native checker and send all observer frames from Node.
      const helper = join(root, "helper");
      const quote = value => `'${value.replaceAll("'", "'\\''")}'`;
      const route = JSON.stringify({ generation, socket, status: "paired" });
      await writeFile(helper, `#!/bin/sh\ncase "$1" in\n  copilot-pairing-route) printf '%s\\n' ${quote(route)};;\n  harness-peer) exec ${quote(peerHelper)} harness-peer;;\n  *) exit 2;;\nesac\n`, { mode: 0o700 });
      await writeFile(join(root, "peer_helper.mjs"), `export const peerHelper = ${JSON.stringify(helper)};\n`);
      const { stdout, stderr } = await promisify(execFile)(process.execPath, [join(root, "copilot_entry.mjs")], {
        env: {}, timeout: 10000, maxBuffer: 4096,
      });
      assert.equal(stdout, "");
      assert.equal(stderr, "");
    } finally { await rm(root, { recursive: true, force: true }); }
  });
  assert.deepEqual(calls.map(call => call.id), ["copilot-paired-attach", "copilot-paired-pulse", "copilot-paired-terminal"]);
  assert.equal(calls[2].params.observer_id, calls[1].params.observer_id);
  assert.deepEqual(calls[2].params.counters, { input_tokens: 10, output_tokens: 4 });
});

test("managed attachment sends no pane and requires a receipt for the selected generation", async () => {
  const operation = ({ session, peerHelper }, _original, socket) =>
    managedCopilotTransport({ session, peerHelper }).attach({ socket, generation: 7 });
  const reply = receipt();
  reply.id = "copilot-paired-attach";
  Object.assign(reply.result, { pairing_generation: 7, observer_epoch: 3, observer_instance: "copilot-managed-hooks-1" });
  const result = await exchange(frame(JSON.stringify(reply)), request => {
    assert.deepEqual(request, { jsonrpc: "2.0", id: "copilot-paired-attach", method: "agent/external/copilot-paired-attach",
      params: { pairing_generation: 7, external_session_id: "session-a" } });
  }, true, peerHelper, 1, operation);
  assert.equal(result.pairing_generation, 7);
  assert.equal(result.observer_epoch, 3);
  assert(Object.isFrozen(result));
  reply.result.pairing_generation = 6;
  assert.equal(await exchange(frame(JSON.stringify(reply)), undefined, false, peerHelper, 1, operation), undefined);
  assert.equal(await exchange(null, undefined, false, "/tmp/mez-copilot-deliberately-absent-helper", 0, operation), undefined);
});

test("managed pulse rejects a receipt from an old route and a cancelled transport", async () => {
  for (const [generation, signal] of [[6, undefined], [7, AbortSignal.abort()]]) {
    assert.equal(await exchange(null, undefined, false, peerHelper, 0, ({ session, peerHelper }, original, socket) =>
      managedCopilotTransport({ session, peerHelper }).pulse({ socket, generation: 7 },
        { ...original, pairing_generation: generation }, "b".repeat(64), 1, signal)), undefined);
  }
  const id = "copilot-paired-pulse";
  const reply = frame(JSON.stringify({ jsonrpc: "2.0", id, result: { pairing_generation: 7, observed: true, sequence: 1, changed: true } }));
  assert.deepEqual(await exchange(reply, request => {
    assert.deepEqual(request, { jsonrpc: "2.0", id, method: `agent/external/${id}`,
      params: { external_session_id: "session-a", pairing_generation: 7, generation: 1, observer_epoch: 3,
        observer_witness: "a".repeat(64), observer_id: "b".repeat(64), sequence: 1 } });
  }, false, peerHelper, 1, ({ session, peerHelper }, original, socket) =>
    managedCopilotTransport({ session, peerHelper }).pulse({ socket, generation: 7 },
      { ...original, pairing_generation: 7, observer_epoch: 3 }, "b".repeat(64), 1)),
  { observed: true, sequence: 1, changed: true });
});

test("managed pulse requires an exact generation-bound retirement, not a generic RPC error", async () => {
  const id = "copilot-paired-pulse";
  const operation = ({ session, peerHelper }, original, socket) =>
    managedCopilotTransport({ session, peerHelper }).pulse({ socket, generation: 7 },
      { ...original, pairing_generation: 7, observer_epoch: 3 }, "b".repeat(64), 1);
  const reply = fields => exchange(frame(JSON.stringify({ jsonrpc: "2.0", id, ...fields })),
    undefined, false, peerHelper, 1, operation);
  for (const code of [-32002, -32005, -32006, -32011]) {
    assert.equal(await reply({ error: { code, message: "PRIVATE" } }), undefined);
  }
  for (const result of [{ observer_retired: true },
    { pairing_generation: 6, observer_retired: true },
    { pairing_generation: 7, observer_retired: false },
    { pairing_generation: 7, observer_retired: true, extra: "PRIVATE" }]) {
    assert.equal(await reply({ result }), undefined);
  }
  assert.deepEqual(await reply({ result: { pairing_generation: 7, observer_retired: true } }),
    { observed: false, terminal: true });
});

/** Rejection, changed epochs/sessions, private extras and duplicate aliases
 * cannot turn arbitrary reply data into current observer selectors.
 */
test("Copilot attachment rejects ambiguous or private public receipts", async () => {
  const replies = [];
  for (const [key, value] of [["external_session_id", "other"], ["observer_epoch", 2],
    ["observer_instance", "replacement"], ["generation", 0], ["controls", ["send"]],
    ["lease_seconds", 600], ["launch_token", "PRIVATE"], ["usage", "durable"]]) {
    const reply = receipt(); reply.result[key] = value; replies.push(JSON.stringify(reply));
  }
  replies.push('{"jsonrpc":"2.0","id":"copilot-attach","error":{"message":"PRIVATE"}}');
  replies.push(JSON.stringify(receipt()).replace('"generation":1', '"generation":1,"generat\\u0069on":1'));
  replies.push(JSON.stringify(receipt()).replace('"id":"copilot-attach"', '"id":"copilot-attach","id":"copilot-attach"'));
  for (const reply of replies) assert.equal(await exchange(frame(reply)), undefined);
});

/** Physical framing limits fail closed, including short bodies, oversized
 * lengths, extra frames, missing content type and invalid UTF8 body bytes.
 */
test("Copilot attachment bounds malformed and oversized framed replies", async () => {
  const raw = JSON.stringify(receipt());
  for (const reply of [
    "x".repeat(300), `Content-Length: 8193\r\nContent-Type: ${type}\r\n\r\n`,
    `Content-Length: 2\r\n\r\n{}`, frame(raw).slice(0, -3), frame(raw) + frame(raw),
    Buffer.concat([Buffer.from(`Content-Length: 1\r\nContent-Type: ${type}\r\n\r\n`), Buffer.from([0xff])]),
  ]) assert.equal(await exchange(reply), undefined);
});

/** Malformed routing/session hints are inert before connection, and missing
 * sockets do not trigger alternate route discovery, helper launch or retries.
 */
test("Copilot attachment refuses invalid hints without fallback", async () => {
  for (const fields of [undefined, {}, { mez: "relative", pane: "%1", session: "session-a" },
    { mez: "/tmp/absent", pane: "%1", session: "x".repeat(129) },
    { mez: "/tmp/absent", pane: "%1\n", session: "session-a" },
    { mez: "/tmp/bad\nroute", pane: "%1", session: "session-a" },
    { mez: "/tmp/mez-copilot-deliberately-absent.sock", pane: "%1", session: "session-a" },
  ]) assert.equal(await attachCopilotObserver(fields), undefined);
});

/** A connected peer that never replies cannot retain the extension's startup
 * work indefinitely. The timeout closes its socket without changing routes or
 * resending, and the fixture tears down only its own server and tree.
 */
test("Copilot attachment times out a stalled peer without retry", { timeout: 10000 }, async () => {
  const start = performance.now();
  assert.equal(await exchange(null), undefined);
  assert(performance.now() - start >= 2500);
});

/** A missing checker or a negative native-check acknowledgment must prevent
 * every metadata byte from being sent, rather than fall back to path ownership
 * or trust an unsolicited response. The fake negative checker grants nothing.
 */
test("Copilot attachment writes nothing without a positive peer check", async () => {
  assert.equal(await exchange(frame(JSON.stringify(receipt())), () => assert.fail("metadata sent"), false,
    "/tmp/mez-copilot-deliberately-absent-helper", 0), undefined);
  const directory = await mkdtemp("/tmp/mez-copilot-negative-peer-");
  const helper = join(directory, "checker");
  try {
    await writeFile(helper, "#!/bin/sh\nprintf '%s\\n' '{\"protocol\":\"external-peer/1\",\"verified\":false}'\n", { mode: 0o700 });
    assert.equal(await exchange(frame(JSON.stringify(receipt())), () => assert.fail("metadata sent"), false,
      helper, 0), undefined);
  } finally { await rm(directory, { recursive: true, force: true }); }
});

/** Pulses carry only original public selectors, a nonce and counter. Typed
 * refusal stops the local loop, while transient errors cannot forge an ACK.
 */
test("Copilot pulse transport uses fixed original selectors and typed ACKs", async () => {
  const envelope = result => JSON.stringify({ jsonrpc: "2.0", id: "copilot-pulse", result });
  assert.deepEqual(await exchange(frame(envelope({ observed: true, sequence: 1, changed: false })), request => {
    assert.deepEqual(request, { jsonrpc: "2.0", id: "copilot-pulse", method: "agent/external/copilot-pulse",
      params: { pane_id: "%1", external_session_id: "session-a", generation: 1,
        observer_witness: "a".repeat(64), observer_id: "b".repeat(64), sequence: 1 } });
  }, false, peerHelper, 1, "pulse"), { observed: true, sequence: 1, changed: false });
  for (const result of [{ observed: true, sequence: 2, changed: true }, { observed: true, sequence: 1, changed: true, title: "PRIVATE" }]) {
    assert.equal(await exchange(frame(envelope(result)), undefined, false, peerHelper, 1, "pulse"), undefined);
  }
  const error = code => JSON.stringify({ jsonrpc: "2.0", id: "copilot-pulse", error: { code, message: "PRIVATE" } });
  assert.deepEqual(await exchange(frame(error(-32002)), undefined, false, peerHelper, 1, "pulse"), { observed: false, terminal: true });
  assert.equal(await exchange(frame(error(-32000)), undefined, false, peerHelper, 1, "pulse"), undefined);
});

/** Fixed terminal transport copies only frozen metadata and requires an exact
 * durable ACK; duplicate receipts remain successful without repeated expense.
 */
test("Copilot terminal transport allows only exact metadata and durable ACKs", async () => {
  const report = Object.freeze({ call_id: "c".repeat(64), model: "fixture-model",
    counters: Object.freeze({ input_tokens: 10, output_tokens: 4, cached_input_tokens: 3 }) });
  const result = { accepted: true, durable: true, applied: false, revision: 1,
    coverage: { source: "terminal-observation-external-reported", origin: "unattributed", reasoning_known: false } };
  const operation = (options, original) => reportCopilotTerminal(options, original, "b".repeat(64), report);
  const response = await exchange(frame(JSON.stringify({ jsonrpc: "2.0", id: "copilot-terminal", result })), request => {
    assert.deepEqual(request, { jsonrpc: "2.0", id: "copilot-terminal", method: "agent/external/copilot-terminal",
      params: { pane_id: "%1", external_session_id: "session-a", generation: 1,
        observer_witness: "a".repeat(64), observer_id: "b".repeat(64), ...report } });
  }, false, peerHelper, 1, operation);
  assert.deepEqual(response, { accepted: true, durable: true, applied: false, revision: 1 });
  for (const invalid of [{ ...result, durable: false }, { ...result, revision: 0 },
    { ...result, content: "PRIVATE" }, { ...result, coverage: { ...result.coverage, origin: "guessed" } }]) {
    assert.equal(await exchange(frame(JSON.stringify({ jsonrpc: "2.0", id: "copilot-terminal", result: invalid })),
      () => {}, false, peerHelper, 1, operation), undefined);
  }
  for (const invalid of [{ ...report, prompt: "PRIVATE" }, { ...report, model: "   " },
    { ...report, counters: { ...report.counters, cost: 1 } },
    { ...report, counters: { ...report.counters, cached_input_tokens: 11 } }]) {
    assert.equal(await exchange(null, () => {}, false, peerHelper, 0,
      (options, original) => reportCopilotTerminal(options, original, "b".repeat(64), invalid)), undefined);
  }
});

/** Diagnostic transport admits only fixed reasons, with an exact bounded ACK.
 * It cannot carry a raw vendor error, content or a caller-selected RPC method.
 */
test("Copilot usage gaps have a fixed content-free vocabulary", async () => {
  const response = await exchange(frame(JSON.stringify({ jsonrpc: "2.0", id: "copilot-usage-gap",
    result: { observed: true, reason: "queue-pressure" } })), request => {
    assert.equal(request.method, "agent/external/copilot-usage-gap");
    assert.equal(request.params.reason, "queue-pressure");
    assert.deepEqual(Object.keys(request.params).sort(),
      ["external_session_id", "generation", "observer_id", "observer_witness", "pane_id", "reason"]);
  }, false, peerHelper, 1, (options, original) => reportCopilotUsageGap(options, original, "b".repeat(64), "queue-pressure"));
  assert.deepEqual(response, { observed: true, reason: "queue-pressure" });
  assert.equal(await exchange(null, () => {}, false, peerHelper, 0,
    (options, original) => reportCopilotUsageGap(options, original, "b".repeat(64), "PRIVATE")), undefined);
});

/** Routing hints only decide whether to attempt SDK setup. They perform no I/O
 * and never grant source authority; configured but unavailable routes may retry.
 */
test("Copilot SDK setup requires bounded ordinary routing hints", () => {
  assert.equal(copilotRoutingConfigured("/tmp/control.sock\x1fIGNORED", "%1"), true);
  for (const [mez, pane] of [[undefined, undefined], ["relative", "%1"],
    ["/tmp/control.sock", "caller-label"], ["/tmp/\nsocket", "%1"],
    ["/" + "x".repeat(8193), "%1"], ["/tmp/control.sock", "%" + "1".repeat(64)]]) {
    assert.equal(copilotRoutingConfigured(mez, pane), false);
  }
});
