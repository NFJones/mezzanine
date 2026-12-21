/** Managed extension lifetime. The resolver supplies routing data only. The
 * extension-owned transport must obtain an observer receipt and positive pulse
 * acknowledgement; neither a route nor a skipped pulse qualifies delivery.
 */
import { randomBytes } from "node:crypto";
import { createCopilotUsageReporter } from "./copilot_usage.mjs";

const paired = route => route?.status === "paired" && typeof route.socket === "string"
  && Number.isSafeInteger(route.generation) && route.generation > 0;

/** The caller must have confirmed managed topology before subscribing. One
 * serialized resolver probe runs at a time. A separate cancellable observer
 * operation may be in flight so route checks never wait for an old receipt.
 */
export function startManagedCopilotObserver({ session, initial, resolveRoute, attach, pulse, send, gap,
  setTimeout = globalThis.setTimeout, clearTimeout = globalThis.clearTimeout } = {}) {
  const shutdown = new AbortController();
  let epoch = 1, binding, active, timer, run;

  const retire = (observerLost = false) => {
    const previous = active;
    active = undefined;
    if (!previous && !observerLost) return;
    if (!Number.isSafeInteger(epoch + 1)) stop();
    else usage.suspendForHandoff(++epoch, observerLost);
    previous?.controller.abort();
  };
  const stop = () => {
    if (shutdown.signal.aborted) return;
    shutdown.abort();
    if (timer !== undefined) clearTimeout(timer);
    retire();
    usage.stop();
  };
  const deliver = async (transport, payload) => {
    const issued = active;
    if (!issued?.binding.receipt || !issued.proven) return;
    const { route, receipt, nonce } = issued.binding;
    let reply;
    try { reply = await transport(route, receipt, nonce, payload, issued.controller.signal); }
    catch { /* unavailable transport requires another route check */ }
    if (active !== issued) return;
    if (reply?.terminal === true) { stop(); return; }
    if (!reply) { recheck(); return; }
    return reply;
  };
  const usage = createCopilotUsageReporter({
    send: report => deliver(send, report), gap: reason => deliver(gap, reason), setTimeout, clearTimeout,
  });

  async function prove(issued) {
    if (issued.busy) return;
    issued.busy = true;
    const owner = issued.binding, { signal } = issued.controller;
    try {
      if (!owner.receipt || owner.refreshReceipt) {
        const receipt = await attach(owner.route, signal);
        if (active !== issued || !receipt) return;
        if (receipt.terminal === true) { stop(); return; }
        if (!Number.isSafeInteger(receipt.run_id) || receipt.run_id <= 0) return;
        if (run !== undefined && receipt.run_id !== run) { stop(); return; }
        run ??= receipt.run_id;
        if (owner.receipt && owner.receipt.observer_witness !== receipt.observer_witness) {
          owner.nonce = randomBytes(32).toString("hex");
          owner.sequence = 1;
        }
        owner.receipt = receipt;
        owner.refreshReceipt = false;
      }
      const sequence = owner.sequence;
      const reply = await pulse(owner.route, owner.receipt, owner.nonce, sequence, signal);
      if (active !== issued) return;
      if (reply?.observed === false && reply.terminal === true) { stop(); return; }
      if (reply?.observed !== true || reply.sequence !== sequence || typeof reply.changed !== "boolean") {
        owner.refreshReceipt = true;
        recheck();
        return;
      }
      if (!Number.isSafeInteger(sequence + 1)) { stop(); return; }
      owner.sequence++;
      issued.proven = true;
      owner.wasProven = true;
      usage.acknowledgePulse(reply, sequence, issued.epoch);
    } catch {
      if (active === issued) recheck();
    } finally { issued.busy = false; }
  }

  function accept(route) {
    if (!paired(route) || (binding && (route.generation < binding.route.generation
        || (route.generation === binding.route.generation && route.socket !== binding.route.socket)))) {
      retire();
      return;
    }
    if (!binding || route.generation > binding.route.generation) {
      // A newer generation confirms a handoff even if an earlier waiting or
      // transient result already suspended the old observer. A route alone
      // never reported observer health: only record loss of a proven owner.
      retire(binding?.wasProven === true);
      binding = { route: Object.freeze({ socket: route.socket, generation: route.generation }),
        nonce: randomBytes(32).toString("hex"), sequence: 1 };
    }
    if (!shutdown.signal.aborted) {
      active ??= { binding, epoch, controller: new AbortController() };
      void prove(active);
    }
  }

  function recheck() {
    retire();
    // If there is no timer, a serialized resolver probe is already underway.
    if (timer === undefined) return;
    clearTimeout(timer);
    timer = undefined;
    try { schedule(); } catch { stop(); }
  }

  function schedule() {
    if (shutdown.signal.aborted) return;
    const scheduled = setTimeout(async () => {
      if (shutdown.signal.aborted || timer !== scheduled) return;
      timer = undefined;
      let route;
      try { route = await resolveRoute(shutdown.signal); } catch { /* unavailable is not a fallback */ }
      if (shutdown.signal.aborted) return;
      try { accept(route); schedule(); } catch { stop(); }
    }, active?.proven ? 10000 : 1000);
    timer = scheduled;
    scheduled?.unref?.();
  }

  try {
    if (initial?.status === "waiting" || paired(initial)) {
      // Register shutdown first: a late attach must not start another lifetime.
      session.on("session.shutdown", stop);
      if (!shutdown.signal.aborted) session.on("assistant.usage", event => usage.observe(event));
      if (!shutdown.signal.aborted) { accept(initial); schedule(); }
    } else stop();
  } catch { stop(); }
  return Object.freeze({ stop });
}
