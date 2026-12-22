/** Ordinary Pi callback wiring. Registration/loading does no I/O; each genuine
 * start acquires one process lease, then uses the native-qualified shared client.
 * Existing createPiObserver projects content-free facts; daemon LifecycleOwner
 * owns provisional/final status and UI restoration. No vendor mutation/launch,
 * transcript access, forced session selectors or credential environment. */
import { randomUUID } from "node:crypto";
import { createPiObserver } from "./pi_observer.mjs";
import { createPiUsageObserver } from "./pi_usage.mjs";
import { createPersistentTelemetryClient, discoverPersistentRoute } from "./persistent_client.mjs";

const ownerKey = Symbol.for("mezzanine.pi.ordinary-owner.v1");
const sessionId = value => typeof value === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(value);
const starts = new Set(["startup", "reload", "new", "resume", "fork"]);
const stops = new Set(["quit", "reload", "new", "resume", "fork"]);

/** Injectable resource-free registration boundary for offline event fixtures.
 * Only options selected by compiled adapter/test code reach the client factory. */
export function registerOrdinaryPiObserver(pi, options = {}) {
  const env = options.env ?? process.env;
  if (!discoverPersistentRoute(env)) return;
  let state = options.owner;
  let lease;
  let projected;
  let usage;
  let retired = false;
  const owner = () => state ??= globalThis[ownerKey] ??= {};
  const disconnect = client => {
    if (typeof client?.disconnect === "function") client.disconnect();
    else client?.detach();
  };
  const fail = owned => {
    owned.failed = true;
    owned.cancelUsageRetries?.();
  };
  const cancel = owned => {
    fail(owned);
    owned.cancelled = true;
    // Close only this process-owned telemetry transport, retaining exact
    // instance/predecessor metadata for a later genuine reload recovery.
    disconnect(owned.client ?? owner().client);
  };
  const queue = (owned, operation) => {
    const state = owner();
    const pending = state.pending ?? 0;
    if (pending >= 32) { cancel(owned); return false; }
    state.pending = pending + 1;
    state.tail = (state.tail ?? Promise.resolve()).then(operation)
      .catch(() => { cancel(owned); })
      .finally(() => { state.pending--; });
    return true;
  };
  const forward = item => {
    const owned = lease;
    if (!owned || owner().lease !== owned || owned.failed || item.session !== owned.session) return false;
    return queue(owned, async () => {
      if (owned.failed || !owned.client) return;
      const result = await owned.client.piObservation(item.event);
      if (!result?.delivered) fail(owned);
    });
  };
  pi.on("session_start", (event, ctx) => {
    try {
      const reason = event.reason;
      if (retired || lease || !starts.has(reason)) return;
      const session = ctx.sessionManager.getSessionId();
      if (!sessionId(session)) return;
      const state = owner();
      const transition = state.transition;
      if (state.lease || state.closed || (transition && (transition.reason !== reason
          || (reason === "reload" && transition.session !== session)))) return;
      // Carry the fixed diagnostic even if this callback lease never gets a
      // transport. Only a later successful exact reload can disclose it.
      const owned = { session, instance: randomUUID(), failed: false, cancelled: false,
        inheritedUsageGap: reason === "reload" ? transition?.usageGap : undefined };
      state.lease = owned;
      state.transition = undefined;
      lease = owned;
      projected = new Map();
      createPiObserver(session, forward)({ on(type, callback) { projected.set(type, callback); } });
      state.usageRecent ??= new Map();
      usage = createPiUsageObserver(owned, operation => queue(owned, operation), state.usageRecent, options.now, reason => { owned.usageGap = reason; }, {
        retryScheduler: options.retryScheduler,
        isCurrent: () => owner().lease === owned && !owner().closed,
      });
      owned.cancelUsageRetries = usage.cancelRetries;
      queue(owned, async () => {
        if (owned.cancelled) return;
        const previous = state.client;
        let client;
        if (reason === "reload" && previous) {
          // Failed reloads can leave the exact transport with an older lease.
          const predecessor = state.clientOwner;
          if (predecessor?.client !== previous || predecessor.session !== session) { fail(owned); return; }
          // An acknowledged handle can create an exact successor after EOF.
          // A lost reconnect reply can supersede even an acknowledged handle.
          if (previous.hasPendingEnrollment?.() ?? !predecessor.started) {
            const recovered = await previous.start();
            if (owned.cancelled || !recovered) { disconnect(previous); fail(owned); return; }
          }
          client = previous.successor(owned.instance);
          if (!client) { disconnect(previous); fail(owned); return; }
        } else {
          // A bare enrollment has no exact native predecessor to inherit from.
          owned.inheritedUsageGap = undefined;
          const peerHelper = options.peerHelper ?? (await import("./peer_helper.mjs")).peerHelper;
          if (owned.cancelled) return;
          client = (options.createClient ?? createPersistentTelemetryClient)({ harness: "pi",
            session, instance: owned.instance, version: "best-effort", displayName: "Pi",
            peerHelper, env });
        }
        if (owned.cancelled) { disconnect(client); return; }
        if (!client) { fail(owned); return; }
        // Keep the exact attempted instance/predecessor even after reply loss.
        // A later genuine reload can recover that same attempt rather than
        // guessing from an old handle which may already have been replaced.
        owned.client = client;
        state.client = client;
        state.clientOwner = owned;
        if (previous && previous !== client) previous.detach();
        const started = await client.start();
        if (owned.cancelled) { disconnect(client); return; }
        if (!started) { fail(owned); return; }
        owned.started = true;
        const result = await client.piObservation({ type: "session_start", reason });
        if (!result?.delivered) fail(owned);
        // An actual pre-readiness callback already queued its own disclosure.
        // Only the same qualified source can replay an inherited gap. A fresh
        // current disclosure supersedes it and must not be published twice.
        if (!owned.failed && owned.inheritedUsageGap && !owned.usageGap) {
          const reason = owned.inheritedUsageGap;
          owned.lastUsageGap = reason;
          const gap = await client.piObservation({ type: "usage_gap", reason });
          if (!gap?.delivered) fail(owned);
        }
      });
    } catch { /* invalid/stale context does not alter Pi */ }
  });
  for (const type of ["turn_start", "message_start", "message_update", "message_end", "turn_end"]) {
    pi.on(type, (event, ctx) => {
      try {
        const owned = lease;
        if (!owned || owner().lease !== owned || owned.failed || ctx.sessionManager.getSessionId() !== owned.session) return;
        if (type === "turn_start") usage.turnStart(event);
        else if (type === "message_start" || type === "message_update") usage.messageIdentity(event);
        else if (type === "message_end") usage.messageEnd(event);
        else usage.turnEnd(event);
      } catch { /* accounting observation cannot modify a Pi request/boundary */ }
    });
  }
  // Auxiliary usage presence has no attributable request/provider contract.
  // Report only that fixed coverage gap under the exact current session owner;
  // never inspect summaries, tool bodies, counters or selected-model metadata.
  for (const type of ["session_compact", "session_tree"]) {
    pi.on(type, (event, ctx) => {
      try {
        const owned = lease;
        if (!owned || owner().lease !== owned || owned.failed || ctx.sessionManager.getSessionId() !== owned.session) return;
        usage.auxiliary(event);
      } catch { /* auxiliary reporting remains synchronous and neutral */ }
    });
  }
  for (const type of ["agent_start", "ui_prompt_start", "ui_prompt_end", "agent_before_settle", "agent_settled", "session_shutdown"]) {
    pi.on(type, (event, ctx) => {
      try {
        const owned = lease;
        if (!owned || owner().lease !== owned || ctx.sessionManager.getSessionId() !== owned.session) return;
        if (type === "session_shutdown" && !stops.has(event.reason)) return;
        if (type === "agent_start") usage.runStart();
        // Native retirement may revoke the original observer credential. Queue
        // content-free unfinished-request loss before settle/shutdown delivery.
        if (type === "agent_settled" || type === "session_shutdown") usage.close();
        projected.get(type)?.(event, ctx);
        if (type === "session_shutdown") {
          const reason = event.reason;
          queue(owned, async () => {
            // The daemon renews a connected observer even when Pi is idle.
            // Reload retains the exact metadata, never the old socket. Other
            // shutdown facts retire this exact session in the daemon.
            if (reason === "reload") disconnect(owned.client);
            else owned.client?.detach();
          });
          owner().lease = undefined;
          owner().transition = { reason, session: owned.session,
            usageGap: reason === "reload" ? owned.usageGap ?? owned.inheritedUsageGap : undefined };
          if (reason === "quit") owner().closed = true;
          lease = undefined;
          projected = undefined;
          if (reason === "quit" || reason === "reload") retired = true;
        }
      } catch { /* all callbacks remain synchronous, observational and neutral */ }
    });
  }
}
