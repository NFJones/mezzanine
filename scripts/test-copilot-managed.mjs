/** Offline tests of the managed observer lifetime, not native admission. */
import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate as settle } from "node:timers/promises";
import { startManagedCopilotObserver } from "../crates/mez-harness-adapters/src/copilot_managed.mjs";

const waiting = Object.freeze({ status: "waiting" });
const paired = (generation, socket = `/fixture/${generation}.sock`) => ({ status: "paired", generation, socket });
const positive = sequence => ({ observed: true, sequence, changed: true });
const durable = { accepted: true, durable: true };
const deferred = () => {
  let resolve;
  const promise = new Promise(finish => { resolve = finish; });
  return { promise, resolve };
};

function fixture({ initial = paired(1), attach, pulse, send } = {}) {
  const listeners = new Map(), timers = new Map(), probes = [], attaches = [], pulses = [], reports = [], gaps = [];
  let nextTimer = 0, route;
  const current = startManagedCopilotObserver({
    initial,
    session: { on: (name, callback) => listeners.set(name, callback) },
    resolveRoute: signal => { probes.push(signal); return route; },
    attach: async (target, signal) => {
      attaches.push({ target, signal });
      return attach ? attach(target, signal) : Object.freeze({ generation: target.generation, run_id: 1 });
    },
    pulse: async (target, receipt, nonce, sequence, signal) => {
      const call = { target, receipt, nonce, sequence, signal };
      pulses.push(call);
      return pulse ? pulse(call) : positive(sequence);
    },
    send: async (target, receipt, nonce, report, signal) => {
      const call = { target, receipt, nonce, report, signal };
      reports.push(call);
      return send ? send(call) : durable;
    },
    gap: async (target, _receipt, _nonce, reason) => {
      gaps.push({ target, reason });
      return { observed: true, reason };
    },
    setTimeout: (callback, delay) => { timers.set(++nextTimer, { callback, delay }); return nextTimer; },
    clearTimeout: id => timers.delete(id),
  });
  return { ...current, listeners, timers, probes, attaches, pulses, reports, gaps,
    observe() {
      const data = { accounting: { sourceSessionId: "source", usageId: "call", sequence: 1 },
        model: "fixture", inputTokens: 10, outputTokens: 4 };
      listeners.get("assistant.usage")({ type: "assistant.usage", data });
      data.inputTokens = 100;
    },
    async refresh(next) {
      route = next;
      const timer = [...timers].find(([, item]) => item.delay !== 500);
      assert(timer, "one route check must remain scheduled");
      timers.delete(timer[0]);
      await timer[1].callback();
      await settle();
    },
  };
}

test("waiting is silent until attached and positively pulsed", async () => {
  const f = fixture({ initial: waiting, pulse: call => call.sequence === 1 && f.pulses.length === 1
    ? { ...positive(2) } : positive(call.sequence) });
  f.observe();
  assert.equal(f.attaches.length, 0);
  await f.refresh(paired(4));
  assert.equal(f.reports.length, 0);
  await f.refresh(paired(4));
  assert.equal(f.attaches.length, 2);
  assert.deepEqual(f.pulses.map(call => call.sequence), [1, 1]);
  assert.equal(f.pulses[0].nonce, f.pulses[1].nonce);
  assert.equal(f.reports[0].report.counters.input_tokens, 10);
  f.listeners.get("session.shutdown")();
  assert.equal(f.timers.size, 0);
  assert(f.probes.every(signal => signal.aborted));
});

test("same-route replacement restarts proof and retains the pending report", async () => {
  let receipts = 0;
  const f = fixture({
    attach: () => ({ run_id: 1, observer_witness: `witness-${++receipts}` }),
    pulse: call => f.pulses.length === 2 ? undefined : positive(call.sequence),
    send: () => f.reports.length === 1 ? undefined : durable,
  });
  f.observe();
  await settle();
  assert.equal(f.reports.length, 1);
  await f.refresh(paired(1));
  assert.equal(f.reports.length, 1);
  await f.refresh(paired(1));
  assert.equal(f.attaches.length, 2);
  assert.deepEqual(f.pulses.map(call => call.sequence), [1, 2, 1]);
  assert.notEqual(f.pulses[2].nonce, f.pulses[0].nonce);
  assert.equal(f.reports[1].report, f.reports[0].report);
  f.stop();
});

test("a stale attach cannot start a pulse after a newer route or shutdown", async () => {
  const old = deferred(), successor = deferred();
  const f = fixture({ attach: route => route.generation === 1 ? old.promise : successor.promise });
  f.observe();
  await f.refresh(paired(2));
  assert(f.attaches[0].signal.aborted);
  old.resolve({ generation: 1 });
  await settle();
  assert.equal(f.pulses.length, 0);
  f.stop();
  successor.resolve({ generation: 2 });
  await settle();
  assert(f.attaches[1].signal.aborted);
  assert.equal(f.pulses.length, 0);
  assert.equal(f.reports.length, 0);
  assert.equal(f.timers.size, 0);
});

test("an old in-flight report cannot dequeue or stop the successor", async () => {
  const old = deferred(), newPulse = deferred();
  const f = fixture({ send: call => call.target.generation === 1 ? old.promise : durable,
    pulse: call => call.target.generation === 1 ? positive(call.sequence) : newPulse.promise });
  f.observe();
  await settle();
  assert.equal(f.reports.length, 1);
  await f.refresh(waiting);
  assert(f.reports[0].signal.aborted);
  await f.refresh(paired(2));
  old.resolve({ terminal: true });
  await settle();
  assert.equal(f.reports.length, 1);
  newPulse.resolve(positive(1));
  await settle();
  assert.equal(f.reports.length, 2);
  assert.equal(f.reports[0].report, f.reports[1].report);
  assert.notEqual(f.reports[0].nonce, f.reports[1].nonce);
  assert.equal(f.reports[1].receipt.generation, 2);
  assert.deepEqual(f.gaps, [{ target: { socket: "/fixture/2.sock", generation: 2 }, reason: "observer-lost" }]);
  f.stop();
});

test("delivery loss parks retries until the resolver confirms a route", async () => {
  const f = fixture({ send: call => call.target.generation === 1 ? undefined : durable });
  f.observe();
  await settle();
  assert.equal(f.reports.length, 1);
  assert(f.reports[0].signal.aborted);
  assert.deepEqual([...f.timers.values()].map(timer => timer.delay), [1000]);
  await f.refresh(waiting);
  assert.equal(f.reports.length, 1);
  await f.refresh(paired(2));
  assert.equal(f.reports.length, 2);
  assert.equal(f.reports[0].report, f.reports[1].report);
  f.stop();
});

test("transient delivery loss resumes the same route only after a new pulse", async () => {
  const renewed = deferred();
  const f = fixture({
    pulse: call => call.sequence === 1 ? positive(1) : renewed.promise,
    send: () => f.reports.length === 1 ? undefined : durable,
  });
  f.observe();
  await settle();
  assert.equal(f.reports.length, 1);
  const original = f.reports[0];
  assert(original.signal.aborted);

  await f.refresh(paired(1));
  assert.equal(f.attaches.length, 1);
  assert.deepEqual(f.pulses.map(call => call.sequence), [1, 2]);
  assert.equal(f.pulses[1].nonce, original.nonce);
  assert.equal(f.reports.length, 1);
  renewed.resolve(positive(2));
  await settle();
  assert.equal(f.reports.length, 2);
  const resumed = f.reports[1];
  assert.equal(resumed.report, original.report);
  assert.equal(resumed.receipt, original.receipt);
  assert.equal(resumed.nonce, original.nonce);
  assert.deepEqual(resumed.target, original.target);
  assert.deepEqual(f.gaps, []);
  f.stop();
});

test("a stale pulse cannot qualify delivery and a conflicting route cannot attach", async () => {
  const old = deferred(), current = deferred();
  const f = fixture({ pulse: call => call.target.generation === 1 ? old.promise : current.promise });
  f.observe();
  await f.refresh(paired(1, "/fixture/conflicting.sock"));
  assert.equal(f.attaches.length, 1);
  assert(f.pulses[0].signal.aborted);
  await f.refresh(paired(2));
  old.resolve(positive(1));
  await settle();
  assert.equal(f.reports.length, 0);
  current.resolve(positive(1));
  await settle();
  assert.equal(f.reports.length, 1);
  assert.equal(f.reports[0].target.generation, 2);
  f.stop();
});

test("unconfirmed startup starts no SDK listeners, probes or timers", () => {
  for (const initial of [null, {}, { status: "not-managed" }, paired(0)]) {
    const f = fixture({ initial });
    assert.equal(f.listeners.size, 0);
    assert.equal(f.attaches.length, 0);
    assert.equal(f.timers.size, 0);
  }
});

test("exact observer retirement stops the lifetime without sending queued data", async () => {
  for (const refusal of ["attach", "pulse", "report"]) {
    const f = fixture({
      attach: () => refusal === "attach" ? { terminal: true } : { run_id: 1 },
      pulse: call => refusal === "pulse" ? { observed: false, terminal: true } : positive(call.sequence),
      send: () => ({ terminal: true }),
    });
    f.observe();
    await settle();
    assert(f.attaches[0].signal.aborted);
    assert.equal(f.timers.size, 0);
    assert.equal(f.pulses.length, refusal === "attach" ? 0 : 1);
    assert.equal(f.reports.length, refusal === "report" ? 1 : 0);
    f.observe();
    await settle();
    assert.equal(f.reports.length, refusal === "report" ? 1 : 0);
    assert.deepEqual(f.gaps, []);
  }
});

test("a pending report cannot leave its run on same-route refresh or handoff", async () => {
  for (const generation of [1, 2]) {
    let runs = 0;
    const f = fixture({
      attach: () => ({ run_id: ++runs, observer_witness: `witness-${runs}` }),
      pulse: call => call.sequence === 1 ? positive(1) : undefined,
      send: () => undefined,
    });
    f.observe();
    await settle();
    assert.equal(f.reports.length, 1);
    if (generation === 1) await f.refresh(paired(1));
    await f.refresh(paired(generation));
    assert.equal(f.attaches.length, 2);
    assert(f.attaches[1].signal.aborted);
    assert.equal(f.timers.size, 0);
    assert(f.pulses.every(call => call.receipt.run_id === 1));
    assert.equal(f.reports.length, 1);
    assert.deepEqual(f.gaps, []);
  }
});
