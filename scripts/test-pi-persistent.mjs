/** Ordinary Pi callback wiring fixtures. No vendor/provider or native authority
 * is fabricated: injectable clients test only neutral projection/queue ownership. */
import assert from "node:assert/strict";
import test from "node:test";
import { registerOrdinaryPiObserver } from "../crates/mez-harness-adapters/src/pi_persistent.mjs";

const env = { MEZ: "/tmp/fixture.sock\x1fsession=a\x1fwindow=@1\x1fpane=%1\x1fprotocol=mez-control/1", MEZ_PANE: "%1" };

/** Tracks resource opens and content-free facts without retaining callbacks. */
function clients() {
  const records = [];
  const create = options => {
    const record = { options, events: [], opens: 0, disconnected: false, detached: false };
    records.push(record);
    return {
      async start() { record.opens++; record.disconnected = false; return true; },
      status() { return { phase: record.opens && !record.disconnected ? "enrolled" : "connection-lost" }; },
      async piObservation(event) { record.events.push({ ...event }); return { delivered: true }; },
      successor(instance) { return create({ ...options, instance, predecessor: "fixture" }); },
      disconnect() { record.disconnected = true; },
      detach() { record.detached = true; },
    };
  };
  return { records, create };
}

/** Factory exposes only observational on() subscriptions; each callback must
 * remain synchronous/undefined and never mutate the supplied vendor event. */
function load(owner, createClient, extra = {}) {
  const handlers = new Map();
  const pi = new Proxy({ on(type, callback) { handlers.set(type, callback); } }, {
    get(target, key) { assert.equal(key, "on", "vendor mutation API accessed"); return target[key]; },
  });
  registerOrdinaryPiObserver(pi, { owner, createClient, env, peerHelper: "/fixture/mez", ...extra });
  return (event, session = "session-a") => {
    const before = JSON.stringify(event);
    assert.equal(handlers.get(event.type)?.(event, { sessionManager: { getSessionId: () => session } }), undefined);
    assert.equal(JSON.stringify(event), before);
  };
}

test("ordinary genuine session opens once, drops content and fences duplicate/child callbacks", async () => {
  const owner = {};
  const { records, create } = clients();
  const main = load(owner, create);
  const duplicate = load(owner, create);
  assert.equal(records.length, 0, "loading performed resource I/O");
  main({ type: "session_start", reason: "startup", path: "PRIVATE" });
  duplicate({ type: "session_start", reason: "startup" });
  duplicate({ type: "agent_start", prompt: "PRIVATE" });
  main({ type: "agent_start", prompt: "PRIVATE" }, "child-session");
  main({ type: "agent_start", prompt: "PRIVATE" });
  main({ type: "agent_before_settle", outcome: "completed", text: "PRIVATE" });
  main({ type: "agent_settled", error: "PRIVATE" });
  await owner.tail;
  assert.equal(records.length, 1);
  assert.deepEqual(records[0].events, [{ type: "session_start", reason: "startup" },
    { type: "agent_start" }, { type: "agent_before_settle", outcome: "completed" }, { type: "agent_settled" }]);
  assert(!JSON.stringify(records).includes("PRIVATE"));
  main({ type: "session_shutdown", reason: "quit" });
  await owner.tail;
  assert.equal(owner.closed, true);
  assert.equal(records[0].detached, true);
});

test("reload successor and new/resume/fork handoffs are ordered and old closures inert", async () => {
  const owner = {};
  const { records, create } = clients();
  const old = load(owner, create);
  old({ type: "session_start", reason: "startup" });
  old({ type: "agent_start" });
  old({ type: "session_shutdown", reason: "reload" });
  const replacement = load(owner, create);
  replacement({ type: "session_start", reason: "reload" });
  old({ type: "agent_settled" });
  replacement({ type: "agent_start" });
  await owner.tail;
  assert.equal(records.length, 2);
  assert.equal(records[0].detached, true);
  assert.deepEqual(records[1].events, [{ type: "session_start", reason: "reload" }, { type: "agent_start" }]);
  assert.equal(records[1].options.predecessor, "fixture");
  let session = "session-a";
  for (const [reason, next] of [["new", "session-b"], ["resume", "session-a"], ["fork", "branch"]]) {
    replacement({ type: "session_shutdown", reason }, session);
    replacement({ type: "agent_start" }, session);
    replacement({ type: "session_start", reason }, next);
    await owner.tail;
    assert.equal(records.at(-1).options.session, next);
    assert.deepEqual(records.at(-1).events, [{ type: "session_start", reason }]);
    session = next;
  }
});

test("reload disconnects without a successor and never enrolls a mismatched session", async () => {
  const owner = {};
  const { records, create } = clients();
  const old = load(owner, create);
  old({ type: "session_start", reason: "startup" });
  await owner.tail;
  old({ type: "session_shutdown", reason: "reload" });
  await owner.tail;
  assert.equal(records[0].disconnected, true);
  assert.equal(records[0].detached, false, "exact predecessor must remain recoverable");
  const successor = load(owner, create);
  successor({ type: "session_start", reason: "reload" }, "unrelated");
  await owner.tail;
  assert.equal(records.length, 1);
  assert.equal(owner.lease, undefined);
  assert.equal(records[0].opens, 1);
  successor({ type: "session_start", reason: "reload" });
  await owner.tail;
  assert.equal(records[0].opens, 1, "known predecessor was unnecessarily re-enrolled");
  assert.equal(records[0].detached, true);
  old({ type: "session_shutdown", reason: "quit" });
  successor({ type: "agent_start" });
  await owner.tail;
  assert.deepEqual(records[1].events, [{ type: "session_start", reason: "reload" }, { type: "agent_start" }]);
});

test("fresh Pi presentations do not inherit a previous session's usage gap", async () => {
  for (const [reason, next] of [["new", "session-b"], ["resume", "session-a"], ["fork", "branch"]]) {
    const owner = {};
    const { records, create } = clients();
    const emit = load(owner, create);
    emit({ type: "session_start", reason: "startup" });
    await owner.tail;
    emit({ type: "session_compact", compactionEntry: { usage: {} } });
    await owner.tail;
    assert.deepEqual(records[0].events.at(-1), { type: "usage_gap", reason: "response-correlation" });
    emit({ type: "session_shutdown", reason });
    emit({ type: "session_start", reason }, next);
    await owner.tail;
    assert.deepEqual(records[1].events, [{ type: "session_start", reason }]);
  }
});

test("outside Mez and invalid/stale context stay neutral without opening a client", () => {
  let opened = 0;
  const owner = {};
  const inactive = load(owner, () => { opened++; }, { env: {} });
  inactive({ type: "session_start", reason: "startup" });
  const active = load(owner, () => { opened++; });
  active({ type: "session_start", reason: "unknown" });
  active({ type: "session_start", reason: "startup" }, "../private-path");
  assert.equal(opened, 0);
});

/** Persisted turn_end, not early message_end, supplies actual request expense.
 * The real ordinary callback entry must obtain readiness first and project only
 * normalized inert counters; lifecycle settlement remains a separate event. */
test("ordinary finalized Pi request emits checked inclusive usage with stable identity", async () => {
  const owner = {};
  const reports = [];
  let starts = 0;
  const main = load(owner, () => ({
    async start() { return true; },
    async piObservation() { return { delivered: true }; },
    async beginRequest(id) { starts++; return Object.freeze({ request_id: id, admitted_at: 1, source_witness: "a".repeat(64), origin: "unattributed" }); },
    async endRequest(ticket, report) { reports.push({ ticket, report }); return { delivered: true, durable: true, applied: reports.length === 1, revision: 1 }; },
    abandonRequest() {}, detach() {},
  }));
  main({ type: "session_start", reason: "startup" });
  await owner.tail;
  main({ type: "turn_start", turnIndex: 0, timestamp: 1000 });
  await owner.tail;
  const message = { role: "assistant", provider: "actual-provider", model: "requested-model", responseModel: "concrete-model", stopReason: "error", usage: { input: 5, output: 7, cacheRead: 2, cacheWrite: 3, reasoning: 4, cacheWrite1h: 1 }, content: [{ type: "text", text: "PRIVATE" }], errorMessage: "PRIVATE" };
  main({ type: "message_end", message });
  assert.equal(reports.length, 0);
  main({ type: "turn_end", turnIndex: 0, messageEntryId: "persisted-id-a", message, toolResults: [{ private: "PRIVATE" }] });
  await owner.tail;
  assert.equal(starts, 1);
  assert.equal(reports.length, 1);
  assert.equal(reports[0].report.provider, "actual-provider");
  assert.equal(reports[0].report.model, "concrete-model");
  assert.deepEqual(reports[0].report.counters, { input_tokens: 10, output_tokens: 7, cached_input_tokens: 2, cache_write_input_tokens: 3, reasoning_tokens: 4 });
  assert.match(reports[0].report.event_id, /^[a-f0-9]{64}$/);
  assert(!JSON.stringify(reports).includes("PRIVATE"));
});

test("lost replacement reply retains exact attempted instance for next genuine reload", async () => {
  const owner = {};
  const records = [];
  const create = options => {
    const record = { options, starts: 0, detached: false, facts: [] };
    records.push(record);
    return {
      async start() { record.starts++; return !(records.indexOf(record) === 1 && record.starts === 1); },
      successor(instance) { return create({ ...options, instance, from: options.instance }); },
      async piObservation(event) { record.facts.push({ ...event }); return { delivered: true }; },
      detach() { record.detached = true; },
    };
  };
  const first = load(owner, create);
  first({ type: "session_start", reason: "startup" });
  await owner.tail;
  first({ type: "session_shutdown", reason: "reload" });
  const lost = load(owner, create);
  lost({ type: "session_start", reason: "reload" });
  await owner.tail;
  assert.equal(records.length, 2);
  assert.equal(records[1].detached, false, "failed attempted instance was discarded");
  lost({ type: "session_shutdown", reason: "reload" });
  const next = load(owner, create);
  next({ type: "session_start", reason: "reload" });
  await owner.tail;
  assert.equal(records[1].starts, 2, "exact lost attempt was not recovered");
  assert.equal(records[2].options.from, records[1].options.instance);
  assert.equal(records[1].detached, true);
  assert.deepEqual(records[2].facts, [{ type: "session_start", reason: "reload" }]);
});

for (const gapAt of ["startup", "failed-retry"]) test(`two failed reloads retain the exact source and ${gapAt} gap`, async () => {
  const owner = {};
  const records = [];
  const create = options => {
    const record = { options, attempts: 0, facts: [], disposed: false };
    records.push(record);
    return {
      async start() { return ++record.attempts > 2 || records.indexOf(record) !== 1; },
      async piObservation(fact) { record.facts.push(fact); return { delivered: true }; },
      successor(instance) { return create({ ...options, instance, predecessor: options.instance }); },
      disconnect() {}, detach() { record.disposed = true; },
    };
  };
  let emit = load(owner, create);
  emit({ type: "session_start", reason: "startup" });
  await owner.tail;
  const gap = { type: "session_compact", compactionEntry: { usage: {} } };
  if (gapAt === "startup") { emit(gap); await owner.tail; }
  for (const [expectedClients, failed, retry] of [[2, true, false], [2, true, true], [3, false, false]]) {
    emit({ type: "session_shutdown", reason: "reload" });
    emit = load(owner, create);
    emit({ type: "session_start", reason: "reload" });
    if (retry && gapAt === "failed-retry") emit(gap);
    await owner.tail;
    assert.equal(records.length, expectedClients);
    assert.equal(owner.lease.failed, failed);
  }
  assert.equal(records[1].attempts, 3);
  assert.equal(records[1].disposed, true);
  assert.equal(records[2].options.predecessor, records[1].options.instance);
  assert.deepEqual(records[2].facts, [{ type: "session_start", reason: "reload" },
    { type: "usage_gap", reason: "response-correlation" }]);
});

test("reload recovers a pending reconnect even after the first enrollment was acknowledged", async () => {
  const owner = {};
  const records = [];
  const create = options => {
    const record = { starts: 0, pending: false, generation: 1, options };
    records.push(record);
    return {
      async start() { if (record.pending) record.generation++; record.pending = false; record.starts++; return true; },
      hasPendingEnrollment() { return record.pending; },
      async piObservation(fact) {
        if (fact.type === "agent_start") { record.pending = true; return { delivered: false }; }
        return { delivered: true };
      },
      successor(instance) { return create({ ...options, instance, predecessor: record.generation }); },
      disconnect() {}, detach() {},
    };
  };
  const original = load(owner, create);
  original({ type: "session_start", reason: "startup" });
  await owner.tail;
  original({ type: "agent_start" }); // The reconnect committed but its reply was lost.
  await owner.tail;
  assert.equal(records[0].pending, true);
  original({ type: "session_shutdown", reason: "reload" });
  const next = load(owner, create);
  next({ type: "session_start", reason: "reload" });
  await owner.tail;
  assert.equal(records[0].starts, 2);
  assert.equal(records[1].options.predecessor, 2);
  assert.equal(owner.lease.failed, false);
});

test("bounded callback queue loses telemetry without vendor mutation or unbounded facts", async () => {
  const owner = {};
  const { records, create } = clients();
  const main = load(owner, create);
  main({ type: "session_start", reason: "startup" });
  for (let index = 0; index < 100; index++) main({ type: "agent_start", prompt: "PRIVATE" });
  assert(owner.pending <= 32);
  await owner.tail;
  assert.equal(records.length, 0, "canceled queued activation opened a client");
  assert(!JSON.stringify(records).includes("PRIVATE"));
});

test("overflow during asynchronous activation disposes transport and publishes no start", async () => {
  const owner = {};
  const events = [];
  let release;
  let started;
  let stopped = false;
  const entered = new Promise(resolve => { started = resolve; });
  const create = () => ({
    start() { started(); return new Promise(resolve => { release = resolve; }); },
    async piObservation(event) { events.push(event); return { delivered: true }; },
    detach() { stopped = true; },
    disconnect() { stopped = true; },
  });
  const main = load(owner, create);
  main({ type: "session_start", reason: "startup" });
  await entered;
  for (let index = 0; index < 100; index++) main({ type: "agent_start" });
  release(true);
  await owner.tail;
  assert.equal(stopped, true, "canceled activation retained a transport");
  assert.deepEqual(events, [], "canceled activation published fresh telemetry");
  assert.equal(owner.pending, 0);
});

/** Failed durable usage reporting remains disclosed after genuine reload. The
 * successor re-publishes only the sticky reason, never inherits/replays an old
 * client ticket or uses lifecycle settlement as accounting acknowledgment. */
test("ordinary Pi lost-ACK disclosure survives genuine reload without ticket transfer", async () => {
  const owner = {}; const records = [];
  const create = options => {
    const record = { options, events: [], begins: 0 }; records.push(record);
    return { async start() { return true; }, async piObservation(event) { record.events.push(event); return { delivered: true }; },
      async beginRequest(id) { record.begins++; return { request_id: id, admitted_at: 1 }; },
      async endRequest() { return { delivered: false, durable: false }; }, abandonRequest() {}, detach() {},
      successor(instance) { return create({ ...options, instance }); } };
  };
  const main = load(owner, create); main({ type: "session_start", reason: "startup" }); await owner.tail;
  main({ type: "agent_start" }); main({ type: "turn_start", turnIndex: 0 });
  const message = { role: "assistant", provider: "provider", model: "model", stopReason: "error", usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 } };
  main({ type: "message_end", message }); main({ type: "turn_end", turnIndex: 0, messageEntryId: "persisted", message });
  await owner.tail; await owner.tail;
  assert(records[0].events.some(event => event.type === "usage_gap" && event.reason === "durable-acknowledgment"));
  main({ type: "session_shutdown", reason: "reload" });
  const replacement = load(owner, create); replacement({ type: "session_start", reason: "reload" }); await owner.tail;
  assert.deepEqual(records[1].events, [{ type: "session_start", reason: "reload" }, { type: "usage_gap", reason: "durable-acknowledgment" }]);
  replacement({ type: "turn_end", turnIndex: 0, messageEntryId: "persisted", message }); await owner.tail;
  assert.equal(records[1].begins, 0);
});

/** Genuine run/settlement/shutdown boundaries must disclose unavailable final
 * counters before abandoning the original request and before native retirement.
 * The callback never waits for readiness, changes vendor results, or invents cost. */
test("ordinary unfinished Pi request discloses loss before boundary retirement", async () => {
  for (const boundary of [{ type: "agent_start" }, { type: "agent_settled" },
    ...["quit", "reload", "new", "resume", "fork"].map(reason => ({ type: "session_shutdown", reason }))]) {
    const owner = {}; const events = []; let abandoned = 0; let expense = 0; let release; let entered;
    const begun = new Promise(resolve => { entered = resolve; });
    const main = load(owner, () => ({ async start() { return true; },
      async piObservation(event) { events.push(event); return { delivered: true }; },
      beginRequest(id) { entered(); return new Promise(resolve => { release = () => resolve({ request_id: id, admitted_at: 1 }); }); },
      async endRequest() { expense++; return { delivered: true, durable: true, applied: true, revision: 1 }; },
      abandonRequest() { events.push({ type: "abandon" }); abandoned++; }, detach() { events.push({ type: "detach" }); } }));
    main({ type: "session_start", reason: "startup" }); await owner.tail;
    main({ type: "agent_start" }); main({ type: "turn_start", turnIndex: 0 }); await begun;
    main(boundary); release(); await owner.tail; await owner.tail;
    const gap = events.findIndex(event => event.type === "usage_gap" && event.reason === "finalized-counters");
    const retirement = events.findIndex(event => event.type === boundary.type && (event.reason === boundary.reason) && (boundary.type !== "agent_start" || events.indexOf(event) > 1));
    assert(gap >= 0, JSON.stringify({ boundary, events }));
    assert(gap < events.findIndex(event => event.type === "abandon"));
    assert(gap < retirement, JSON.stringify({ boundary, events }));
    assert.equal(abandoned, 1); assert.equal(expense, 0);
  }
});

/** A complete finalized report must not acquire a false loss at settlement,
 * while a reordered historical end cannot cancel the genuine current ticket. */
test("ordinary Pi completed and reordered callbacks preserve current ticket without false boundary loss", async () => {
  const owner = {}; const events = []; let abandoned = 0; let expense = 0;
  const main = load(owner, () => ({ async start() { return true; },
    async piObservation(event) { events.push(event); return { delivered: true }; },
    async beginRequest(id) { return { request_id: id, admitted_at: 1 }; },
    async endRequest() { expense++; return { delivered: true, durable: true, applied: true, revision: 1 }; },
    abandonRequest() { abandoned++; }, detach() {} }));
  main({ type: "session_start", reason: "startup" }); await owner.tail;
  main({ type: "agent_start" }); main({ type: "turn_start", turnIndex: 0 });
  const message = { role: "assistant", provider: "provider", model: "model", stopReason: "stop", usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 } };
  main({ type: "message_end", message }); main({ type: "turn_end", turnIndex: 0, messageEntryId: "complete", message });
  main({ type: "agent_settled" }); await owner.tail;
  assert.equal(expense, 1); assert.equal(abandoned, 0); assert(!events.some(event => event.type === "usage_gap"));
  main({ type: "agent_start" }); main({ type: "turn_start", turnIndex: 0 });
  main({ type: "turn_end", turnIndex: 99, messageEntryId: "historical", message: { ...message } });
  await owner.tail; assert.equal(abandoned, 0);
  const current = { ...message }; main({ type: "message_end", message: current });
  main({ type: "turn_end", turnIndex: 0, messageEntryId: "current", message: current });
  main({ type: "agent_settled" }); await owner.tail;
  assert.equal(expense, 2); assert.equal(abandoned, 0);
});

/** A failed lifecycle/gap callback stays explicitly unavailable in this bounded
 * phase; transport support cannot silently clear the original owner's latch,
 * revive cancellation, or transfer its callback state to a successor. */
test("ordinary Pi lifecycle delivery failure remains latched without implicit recovery", async () => {
  const owner = {}; let events = 0; let begins = 0;
  const main = load(owner, () => ({ async start() { return true; },
    async piObservation() { return { delivered: ++events === 1 }; },
    async beginRequest() { begins++; }, detach() {} }));
  main({ type: "session_start", reason: "startup" }); await owner.tail;
  main({ type: "agent_start" }); await owner.tail; assert.equal(owner.lease.failed, true);
  main({ type: "turn_start", turnIndex: 0 }); await owner.tail;
  assert.equal(begins, 0); assert.equal(owner.lease.failed, true);
});

/** Genuine shutdown:new/start:new replaces the callback lease synchronously,
 * even while original readiness/end delivery is still awaited. Late old-owner
 * failure must retain its original obligation without publishing NEW diagnostic
 * facts into the successor's shared coverage or sending after old detach. A
 * real typed late ACK may settle the original slot but cannot revive coverage.
 * Client results are controlled here; this is not native authority proof. */
test("ordinary late old-owner failure cannot contaminate successor coverage", async t => {
  for (const mode of ["end-undurable", "begin-unavailable", "clock-invalid", "late-durable"]) await t.test(mode, async () => {
    const owner = {}; const records = []; let release; let entered;
    const started = new Promise(resolve => { entered = resolve; });
    const create = () => {
      const record = { events: [], detached: false }; records.push(record);
      const original = records.length === 1;
      return {
        async start() { return true; },
        async piObservation(event) { record.events.push({ ...event }); return { delivered: true }; },
        async beginRequest(id) {
          if (original && ["begin-unavailable", "clock-invalid"].includes(mode)) {
            entered(); await new Promise(resolve => { release = resolve; });
            if (mode === "begin-unavailable") return;
          }
          return Object.freeze({ request_id: id, admitted_at: 10 });
        },
        async endRequest() {
          if (original) {
            entered(); await new Promise(resolve => { release = resolve; });
            return mode === "late-durable" ? { delivered: true, durable: true, applied: true, revision: 1 }
              : { delivered: false, durable: false };
          }
          assert.fail("successor attempted inherited reporting");
        },
        abandonRequest() {}, detach() { record.detached = true; },
      };
    };
    const main = load(owner, create, { now: () => mode === "clock-invalid" ? 0 : 20 });
    main({ type: "session_start", reason: "startup" }); await owner.tail;
    const old = owner.lease;
    main({ type: "agent_start" }); main({ type: "turn_start", turnIndex: 0 });
    const message = { role: "assistant", provider: "provider", model: "model", stopReason: "stop",
      usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 } };
    main({ type: "message_end", message }); main({ type: "turn_end", turnIndex: 0, messageEntryId: "original-entry", message });
    await started;
    main({ type: "session_shutdown", reason: "new" });
    main({ type: "session_start", reason: "new" }, "session-b");
    const successor = owner.lease; assert.notEqual(successor, old);
    assert.equal(owner.usageGap, undefined);
    release();
    for (let remaining = 32; remaining > 0; remaining--) {
      const tail = owner.tail; await tail; if (tail === owner.tail) break;
    }
    assert.equal(owner.usageGap, undefined, "late old-owner failure wrote shared successor gap");
    assert.equal(successor.lastUsageGap, undefined, "successor replayed a stale failure fact");
    assert.equal(successor.usageCoverage, undefined);
    assert.equal(old.usageCoverage, undefined); assert.equal(old.lastUsageGap, undefined);
    assert.equal(records.flatMap(record => record.events).filter(event => event.type === "usage_gap").length, 0,
      "late old-owner failure emitted new diagnostic after teardown");
    assert.equal(records[0].detached, true); assert.equal(successor.failed, false);
    assert.equal(owner.usageRecent.size, 1);
    const slot = [...owner.usageRecent.values()][0].slot;
    assert.equal(slot.owner === old, true); assert.equal(Boolean(slot.durable), mode === "late-durable");
    assert.equal(slot.retryClosed, true); assert.equal(slot.projection !== undefined, true);
    main({ type: "session_shutdown", reason: "quit" }, "session-b"); await owner.tail;
  });
});

/** Current auxiliary counters lack a qualified provider/request boundary. Their
 * presence must disclose unknown coverage without charging them or modifying
 * vendor work. Repeated summaries remain one bounded content-free disclosure. */
test("ordinary Pi auxiliary counters disclose unavailable response attribution", async () => {
  const owner = {};
  const { records, create } = clients();
  const emit = load(owner, create);
  emit({ type: "session_start", reason: "startup" });
  await owner.tail;
  for (const input of [
    { type: "session_compact", compactionEntry: { usage: { input: 100 }, summary: "PRIVATE" } },
    { type: "session_tree", summaryEntry: { usage: { input: 200 }, summary: "PRIVATE" } },
  ]) emit(input);
  await owner.tail;
  assert.deepEqual(records[0].events, [{ type: "session_start", reason: "startup" },
    { type: "usage_gap", reason: "response-correlation" }]);
  assert.equal(owner.lease.failed, false);
  assert(!JSON.stringify(records).includes("PRIVATE"));
});

/** Exact-session and original-lease fencing also applies to observational
 * auxiliary callbacks: empty navigation, a child or retired factory cannot
 * publish a gap or open another client under the current owner's authority. */
test("ordinary Pi auxiliary callbacks retain session and reload lease fences", async () => {
  const owner = {};
  const { records, create } = clients();
  const old = load(owner, create);
  old({ type: "session_start", reason: "startup" });
  await owner.tail;
  old({ type: "session_tree" });
  old({ type: "session_compact", compactionEntry: { usage: {} } }, "child-session");
  old({ type: "session_shutdown", reason: "reload" });
  const current = load(owner, create);
  current({ type: "session_start", reason: "reload" });
  await owner.tail;
  old({ type: "session_compact", compactionEntry: { usage: {} } });
  current({ type: "session_tree", summaryEntry: { usage: {} } }, "child-session");
  await owner.tail;
  assert.equal(records.flatMap(record => record.events).filter(fact => fact.type === "usage_gap").length, 0);
  current({ type: "session_tree", summaryEntry: { usage: {} } });
  await owner.tail;
  assert.equal(records.length, 2);
  assert.deepEqual(records[1].events, [{ type: "session_start", reason: "reload" },
    { type: "usage_gap", reason: "response-correlation" }]);
});

/** Receiver-side control recreation can discard a previously accepted gap.
 * A later genuine auxiliary callback must redisclose its current unsupported
 * attribution, rather than treating process-local last-reason metadata as
 * permanent evidence that the current native receiver still knows the gap.
 * This models receiver observation only, not a fabricated native recovery grant. */
test("ordinary fresh Pi auxiliary observations redisclose after receiver state loss", async () => {
  const owner = {};
  const { records, create } = clients();
  const emit = load(owner, create);
  emit({ type: "session_start", reason: "startup" });
  await owner.tail;
  emit({ type: "session_compact", compactionEntry: { usage: {} } });
  await owner.tail;
  assert.equal(records[0].events.filter(fact => fact.type === "usage_gap").length, 1);
  records[0].events.length = 0; // Only the mock receiver loses observations.
  emit({ type: "session_tree", summaryEntry: { usage: {} } });
  await owner.tail;
  assert.deepEqual(records[0].events, [{ type: "usage_gap", reason: "response-correlation" }]);
});

/** Hold the actual diagnostic operation while many SDK callbacks arrive. They
 * must retain one queue obligation, then permit a later fresh fact after a real
 * receipt. A failed receipt latches failure and cannot be revived by callbacks;
 * no timer, provider request or fabricated native admission is involved. */
test("ordinary Pi auxiliary redisclosure stays bounded through held and failed receipts", async () => {
  for (const delivered of [true, false]) {
    let release; let entered;
    const held = new Promise(resolve => { release = resolve; });
    const started = new Promise(resolve => { entered = resolve; });
    const owner = {}; const { records, create } = clients();
    const emit = load(owner, options => {
      const client = create(options);
      return { ...client, async piObservation(fact) {
        await client.piObservation(fact);
        if (fact.type === "usage_gap") { entered(); await held; return { delivered }; }
        return { delivered: true };
      } };
    });
    emit({ type: "session_start", reason: "startup" });
    await owner.tail;
    emit({ type: "session_compact", compactionEntry: { usage: {} } });
    await started;
    for (let index = 0; index < 1000; index++) emit({ type: "session_tree", summaryEntry: { usage: {} } });
    assert.equal(owner.pending, 1);
    assert.equal(owner.lease.failed, false);
    release(); await owner.tail;
    emit({ type: "session_tree", summaryEntry: { usage: {} } });
    await owner.tail;
    assert.equal(owner.lease.failed, !delivered);
    assert.equal(records[0].events.filter(fact => fact.type === "usage_gap").length, delivered ? 2 : 1);
    assert.equal(owner.pending, 0);
  }
});

/** Interleaved pre-readiness diagnostic classes must not make startup mistake
 * an already queued current auxiliary fact for inherited state. Native startup
 * publishes each queued fact once, without a duplicate baseline or any expense. */
test("ordinary startup does not duplicate a coalesced current auxiliary gap", async () => {
  const owner = {}; const { records, create } = clients();
  const emit = load(owner, create);
  emit({ type: "session_start", reason: "startup" });
  emit({ type: "session_compact", compactionEntry: { usage: {} } });
  emit({ type: "turn_end", turnIndex: 0, messageEntryId: "unmatched-entry", message: {
    role: "assistant", provider: "fixture", model: "fixture", stopReason: "stop",
    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 } } });
  emit({ type: "session_tree", summaryEntry: { usage: {} } });
  await owner.tail;
  assert.deepEqual(records[0].events.filter(fact => fact.type === "usage_gap"),
    [{ type: "usage_gap", reason: "response-correlation" },
      { type: "usage_gap", reason: "unmatched-finalized-event" }]);
  assert.equal(owner.lease.failed, false);
});
