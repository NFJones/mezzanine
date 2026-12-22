/** Offline Pi-shaped process discovering the real installed default package.
 * Only on() callbacks/sessionManager IDs are supplied, never native authority. */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

assert(process.argv.length === 2, "unexpected activation arguments");
for (const key of ["PI_CODING_AGENT_DIR", "MEZ_HARNESS_SESSION", "MEZ_HARNESS_OBSERVER_FD", "MEZ_HARNESS_HELPER", "MEZ_EXTERNAL_LAUNCH_TOKEN"])
  assert(process.env[key] === undefined, "unexpected activation input");
const lifetime = setTimeout(() => { process.exitCode = 1; }, 30000);
const extensionRoot = join(process.env.HOME, ".pi", "agent", "extensions");
const factories = [];
for (const child of readdirSync(extensionRoot, { withFileTypes: true })) {
  if (!child.isDirectory()) continue;
  const directory = join(extensionRoot, child.name);
  const manifest = JSON.parse(readFileSync(join(directory, "package.json"), "utf8"));
  for (const entry of manifest.pi?.extensions ?? []) {
    assert(entry === "index.mjs", "unexpected installed entry");
    factories.push((await import(pathToFileURL(join(directory, entry)).href)).default);
  }
}
assert(factories.length === 1, "installed default package unavailable");
const ownerKey = Symbol.for("mezzanine.pi.ordinary-owner.v1");
const load = () => {
  const handlers = new Map();
  factories[0](new Proxy({ on(type, fn) { handlers.set(type, fn); } }, {
    get(target, key) { assert.equal(key, "on", "vendor mutation API accessed"); return target[key]; },
  }));
  return (event, session = "session-a") => {
    const before = JSON.stringify(event);
    assert.equal(handlers.get(event.type)?.(event, { sessionManager: { getSessionId: () => session } }), undefined);
    assert.equal(JSON.stringify(event), before);
  };
};
const settle = async () => {
  const owner = globalThis[ownerKey];
  assert(owner?.tail, "installed ordinary entry did not enqueue a genuine start");
  await owner.tail;
  assert.equal(owner.client.status().usage, "unavailable-source-continuity");
  assert.equal(owner.lease?.failed ?? false, false, "ordinary Pi telemetry unavailable");
};
try {
  const original = load();
  const duplicate = load();
  assert.equal(globalThis[ownerKey], undefined, "factory opened process resources");
  original({ type: "session_start", reason: "startup", path: "PRIVATE" });
  duplicate({ type: "session_start", reason: "startup" });
  duplicate({ type: "agent_start", prompt: "PRIVATE" });
  original({ type: "agent_start", prompt: "PRIVATE" }, "child-session");
  original({ type: "agent_start", prompt: "PRIVATE" });
  original({ type: "ui_prompt_start", reason: "ui_prompt", kind: "select", prompt: "PRIVATE" });
  original({ type: "ui_prompt_end", reason: "ui_prompt", kind: "select", answer: "PRIVATE" });
  original({ type: "agent_before_settle", outcome: "completed", message: "PRIVATE" });
  original({ type: "agent_settled" });
  await settle();
  const run = globalThis[ownerKey].client.status().run;
  original({ type: "session_shutdown", reason: "reload" });
  const replacement = load();
  replacement({ type: "session_start", reason: "reload" });
  original({ type: "agent_start" });
  replacement({ type: "agent_start" });
  await settle();
  assert.equal(globalThis[ownerKey].client.status().run, run);
  assert.equal(globalThis[ownerKey].client.status().epoch, 2);
  original({ type: "session_shutdown", reason: "quit" });
  replacement({ type: "ui_prompt_start", reason: "ui_prompt", kind: "select" });
  replacement({ type: "ui_prompt_end", reason: "ui_prompt", kind: "select" });
  await settle();
  assert.equal(globalThis[ownerKey].client.status().phase, "enrolled");
  assert.equal(globalThis[ownerKey].client.status().epoch, 2);
  let session = "session-a";
  const runs = new Set([run]);
  // Genuine callback reasons select fresh never-retired targets here. This
  // proves lifecycle metadata/admission, NOT historical same-ID continuity.
  for (const [reason, next] of [["new", "session-b"], ["resume", "session-c-fresh"], ["fork", "branch-d-fresh"]]) {
    replacement({ type: "session_shutdown", reason }, session);
    replacement({ type: "session_start", reason }, next);
    await settle();
    const status = globalThis[ownerKey].client.status();
    assert.equal(status.phase, "enrolled");
    assert.equal(status.epoch, 1);
    assert(!runs.has(status.run), "fresh presentation reused a prior native run");
    runs.add(status.run);
    session = next;
  }
  replacement({ type: "agent_start" }, session);
  replacement({ type: "agent_before_settle", outcome: "completed" }, session);
  replacement({ type: "agent_settled" }, session);
  await settle();
  replacement({ type: "session_shutdown", reason: "quit" }, session);
  await globalThis[ownerKey].tail;
  assert.equal(globalThis[ownerKey].closed, true);
  assert.equal(globalThis[ownerKey].client.status().sourceEnd, "durable");
} finally { globalThis[ownerKey]?.client?.detach(); clearTimeout(lifetime); }
