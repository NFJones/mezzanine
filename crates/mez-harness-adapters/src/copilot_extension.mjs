/** Copilot telemetry transport for the candidate installed graph. The extension
 * writes the frame; the fixed native helper only checks the connected peer.
 * Managed routes select a destination, never a pane or admission authority.
 */
import { createConnection } from "node:net";
import { spawn } from "node:child_process";
import { lstatSync } from "node:fs";
import { dirname, isAbsolute } from "node:path";

const identifier = value => typeof value === "string" && /^[A-Za-z0-9._:-]{1,128}$/.test(value);
const positive = value => Number.isSafeInteger(value) && value > 0;
const digest = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const contentType = "application/vnd.mezzanine.control+json; version=1";
const exact = (value, fields) => value && typeof value === "object" && !Array.isArray(value)
  && Object.keys(value).length === fields.length && Object.keys(value).every(key => fields.includes(key));
const boundedPath = value => typeof value === "string" && isAbsolute(value)
  && Buffer.byteLength(value) <= 4096 && !/\p{Cc}/u.test(value);

function routeFromHints(mez, pane) {
  if (typeof mez !== "string" || mez.length > 8192 || typeof pane !== "string"
      || !/^%[0-9]{1,63}$/.test(pane)) return;
  const route = mez.split("\x1f", 1)[0].trim();
  if (route.startsWith("/") && route.length <= 4096 && !/\p{Cc}/u.test(route)) return route;
}

/** Ordinary hints only decide whether to attempt SDK setup. */
export function copilotRoutingConfigured(mez, pane) {
  return routeFromHints(mez, pane) !== undefined;
}

function trustedPaths(route, helper) {
  const uid = process.geteuid?.();
  if (!Number.isInteger(uid) || typeof helper !== "string" || !isAbsolute(helper)
      || helper.length > 4096 || /\p{Cc}/u.test(helper)) return false;
  try {
    const directory = lstatSync(dirname(route)), socket = lstatSync(route), executable = lstatSync(helper);
    return directory.isDirectory() && directory.uid === uid && (directory.mode & 0o022) === 0
      && socket.isSocket() && socket.uid === uid && (socket.mode & 0o022) === 0
      && executable.isFile() && [uid, 0].includes(executable.uid)
      && (executable.mode & 0o022) === 0 && (executable.mode & 0o111) !== 0;
  } catch { return false; }
}

/** The checker gets the connected FD, but cannot forward telemetry. */
function verifyPeer(socket, helper, signal) {
  return new Promise(resolve => {
    let child, timer, size = 0, done = false;
    const bytes = Buffer.alloc(128);
    const finish = accepted => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      signal.removeEventListener("abort", cancel);
      if (!accepted && child?.exitCode === null && child?.signalCode === null) {
        try { child.kill("SIGKILL"); } catch { /* only the owned checker */ }
      }
      child?.stdout?.destroy();
      bytes.fill(0);
      resolve(accepted);
    };
    const cancel = () => finish(false);
    if (signal.aborted) { finish(false); return; }
    timer = setTimeout(cancel, 1000);
    signal.addEventListener("abort", cancel, { once: true });
    try {
      const fd = socket._handle?.fd;
      if (!Number.isSafeInteger(fd) || fd < 0) { finish(false); return; }
      child = spawn(helper, ["harness-peer"], { shell: false,
        stdio: ["ignore", "pipe", "ignore", fd], env: {} });
      child.once("error", cancel);
      child.stdout.on("error", cancel);
      child.stdout.on("data", chunk => {
        if (done || size + chunk.length > bytes.length) { finish(false); return; }
        chunk.copy(bytes, size);
        size += chunk.length;
      });
      child.once("close", code => finish(code === 0
        && bytes.toString("utf8", 0, size) === '{"protocol":"external-peer/1","verified":true}\n'));
    } catch { finish(false); }
  });
}

/** Reject duplicate and escaped-alias keys before taking a bounded projection. */
function decode(raw) {
  const stack = [];
  for (const match of raw.matchAll(/"(?:[^"\\]|\\.)*"|[{}\[\],:]|[^{}\[\],:\s]+/gu)) {
    const token = match[0];
    if (token === "{" || token === "[") {
      if (stack.length >= 16) return;
      stack.push(token === "{" ? { keys: new Set(), key: true } : {});
    } else if (token === "}" || token === "]") stack.pop();
    else if (token === ",") { if (stack.at(-1)?.keys) stack.at(-1).key = true; }
    else if (token.startsWith('"') && stack.at(-1)?.key) {
      const object = stack.at(-1), key = JSON.parse(token);
      if (object.keys.has(key)) return;
      object.keys.add(key);
      object.key = false;
    }
  }
  return JSON.parse(raw);
}

/** Open one bounded exchange, with no automatic retries or route fallback. */
async function exchange(target, operation, extra, project) {
  try {
    if (!target || target.signal?.aborted || !identifier(target.session)
        || !trustedPaths(target.socket, target.peerHelper)) return;
    const { socket: route, peerHelper, session, pane, generation, signal } = target;
    // operation is code-owned: only the four call sites below can select it.
    const id = `copilot-${generation === undefined ? "" : "paired-"}${operation}`;
    const routeFields = generation === undefined ? { pane_id: pane } : { pairing_generation: generation };
    const body = JSON.stringify({ jsonrpc: "2.0", id, method: `agent/external/${id}`,
      params: { ...routeFields, external_session_id: session, ...extra } });
    return await new Promise(resolve => {
      let socket, timer, size = 0, done = false;
      const bytes = Buffer.alloc(8448), controller = new AbortController();
      const finish = value => {
        if (done) return;
        done = true;
        signal?.removeEventListener("abort", cancel);
        controller.abort();
        clearTimeout(timer);
        socket?.destroy();
        bytes.fill(0);
        resolve(value);
      };
      const cancel = () => finish();
      try {
        signal?.addEventListener("abort", cancel, { once: true });
        timer = setTimeout(cancel, 3000);
        socket = createConnection({ path: route });
        socket.pause();
        socket.once("error", cancel);
        socket.once("close", cancel);
        socket.once("connect", async () => {
          try {
            if (!await verifyPeer(socket, peerHelper, controller.signal) || done) { cancel(); return; }
            socket.write(`Content-Length: ${Buffer.byteLength(body)}\r\nContent-Type: ${contentType}\r\n\r\n${body}`);
            socket.resume();
          } catch { cancel(); }
        });
        socket.on("data", chunk => {
          try {
            if (done || size + chunk.length > bytes.length) { cancel(); return; }
            chunk.copy(bytes, size);
            size += chunk.length;
            const end = bytes.subarray(0, size).indexOf("\r\n\r\n");
            if (end < 0) { if (size > 256) cancel(); return; }
            if (end > 256) { cancel(); return; }
            const header = /^Content-Length: ([1-9][0-9]{0,3})\r\nContent-Type: application\/vnd\.mezzanine\.control\+json; version=1$/.exec(bytes.toString("utf8", 0, end));
            const length = header ? Number(header[1]) : 0;
            if (length === 0 || length > 8192 || size > end + 4 + length) { cancel(); return; }
            if (size !== end + 4 + length) return;
            const reply = decode(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(end + 4, size)));
            if (reply?.jsonrpc !== "2.0" || reply.id !== id) { cancel(); return; }
            // Keep the ordinary contract. Managed conflicts and refusals can
            // also mean a temporarily unavailable route or admission worker.
            if (generation === undefined && exact(reply, ["jsonrpc", "id", "error"])
                && [-32002, -32005, -32006].includes(reply.error?.code)) {
              finish(project(undefined, true));
              return;
            }
            if (!exact(reply, ["jsonrpc", "id", "result"])) { cancel(); return; }
            let value = reply.result;
            if (generation !== undefined) {
              if (value?.pairing_generation !== generation) { cancel(); return; }
              const { pairing_generation: _, ...rest } = value;
              if (exact(rest, ["observer_retired"]) && rest.observer_retired === true) {
                finish(project(undefined, true));
                return;
              }
              value = rest;
            }
            finish(project(value, false));
          } catch { cancel(); }
        });
      } catch { cancel(); }
    });
  } catch { /* transport loss never changes vendor behavior */ }
}

function attachment(target) {
  return exchange(target, "attach", {}, (value, terminal) => {
    const managed = target.generation !== undefined;
    if (managed && terminal) return Object.freeze({ terminal: true });
    const fields = ["protocol", "registered", "controls", "agent_id", "generation",
      "observer_witness", "run_id", "observer_epoch", "observer_instance",
      "external_session_id", "usage", "observer_transport", "expires_at_unix_seconds", "lease_seconds"];
    if (!exact(value, fields) || value.protocol !== "external-agent/1" || value.registered !== true
        || !Array.isArray(value.controls) || value.controls.length !== 0 || !identifier(value.agent_id)
        || !positive(value.generation) || !positive(value.run_id)
        || !(managed ? positive(value.observer_epoch) : value.observer_epoch === 1)
        || !digest(value.observer_witness)
        || value.observer_instance !== (managed ? "copilot-managed-hooks-1" : "copilot-local-hooks-1")
        || value.external_session_id !== target.session || !positive(value.expires_at_unix_seconds)
        || value.lease_seconds !== 60 || value.usage !== "unavailable-source-continuity"
        || value.observer_transport !== "unavailable-curated-freshness") return;
    return Object.freeze({ external_session_id: target.session, generation: value.generation,
      observer_witness: value.observer_witness, run_id: value.run_id,
      observer_epoch: value.observer_epoch, agent_id: value.agent_id,
      ...(managed ? { pairing_generation: target.generation } : {}) });
  });
}

function selectors(target, original, observerId) {
  const fields = ["external_session_id", "generation", "observer_witness", "run_id", "observer_epoch", "agent_id"];
  const managed = target?.generation !== undefined;
  if (managed) fields.push("pairing_generation");
  if (!target || !exact(original, fields) || original.external_session_id !== target.session
      || !positive(original.generation) || !digest(original.observer_witness) || !positive(original.run_id)
      || !(managed ? positive(original.observer_epoch) : original.observer_epoch === 1)
      || original.pairing_generation !== target.generation
      || !identifier(original.agent_id) || !digest(observerId)) return;
  return { generation: original.generation, observer_witness: original.observer_witness, observer_id: observerId,
    ...(managed ? { observer_epoch: original.observer_epoch } : {}) };
}

async function pulse(target, original, observerId, sequence) {
  try {
    const params = selectors(target, original, observerId);
    if (!params || !positive(sequence)) return;
    return await exchange(target, "pulse", { ...params, sequence }, (value, terminal) => {
      if (terminal) return Object.freeze({ observed: false, terminal: true });
      if (!exact(value, ["observed", "sequence", "changed"]) || value.observed !== true
          || value.sequence !== sequence || typeof value.changed !== "boolean") return;
      return Object.freeze({ observed: true, sequence, changed: value.changed });
    });
  } catch { /* invalid observer data */ }
}

async function terminalReport(target, original, observerId, report) {
  try {
    const params = selectors(target, original, observerId);
    const fields = ["input_tokens", "output_tokens", "reasoning_tokens", "cached_input_tokens", "cache_write_input_tokens"];
    const counters = report?.counters;
    if (!params || !exact(report, ["call_id", "model", "counters"]) || !digest(report.call_id)
        || typeof report.model !== "string" || report.model.trim().length === 0 || Buffer.byteLength(report.model) > 128
        || /[\p{Cc}\u202a-\u202e\u2066-\u2069]/u.test(report.model)
        || !counters || typeof counters !== "object" || Array.isArray(counters)
        || !Object.keys(counters).every(key => fields.includes(key))
        || !Object.hasOwn(counters, "input_tokens") || !Object.hasOwn(counters, "output_tokens")
        || !Object.values(counters).every(value => Number.isSafeInteger(value) && value >= 0)
        || (counters.reasoning_tokens ?? 0) > counters.output_tokens
        || (counters.cached_input_tokens ?? 0) > counters.input_tokens
        || (counters.cache_write_input_tokens ?? 0) > counters.input_tokens
        || (counters.cached_input_tokens ?? 0) > counters.input_tokens - (counters.cache_write_input_tokens ?? 0)) return;
    const metadata = { ...params, call_id: report.call_id, model: report.model, counters: { ...counters } };
    return await exchange(target, "terminal", metadata, (value, terminal) => {
      if (terminal) return Object.freeze({ terminal: true });
      if (!exact(value, ["accepted", "durable", "applied", "revision", "coverage"])
          || value.accepted !== true || value.durable !== true || typeof value.applied !== "boolean"
          || !positive(value.revision) || !exact(value.coverage, ["source", "origin", "reasoning_known"])
          || value.coverage.source !== "terminal-observation-external-reported"
          || value.coverage.origin !== "unattributed" || typeof value.coverage.reasoning_known !== "boolean") return;
      return Object.freeze({ accepted: true, durable: true, applied: value.applied, revision: value.revision });
    });
  } catch { /* invalid report data */ }
}

async function usageGap(target, original, observerId, reason) {
  try {
    const params = selectors(target, original, observerId);
    if (!params || !["missing-identity", "counters-unavailable", "invalid-counters", "queue-pressure",
      "delivery-unavailable", "observer-lost"].includes(reason)) return;
    return await exchange(target, "usage-gap", { ...params, reason }, (value, terminal) => {
      if (terminal) return Object.freeze({ terminal: true });
      if (!exact(value, ["observed", "reason"]) || value.observed !== true || value.reason !== reason) return;
      return Object.freeze({ observed: true, reason });
    });
  } catch { /* invalid gap data */ }
}

function ordinary({ mez, pane, session, peerHelper } = {}) {
  const socket = routeFromHints(mez, pane);
  if (socket) return { socket, pane, session, peerHelper };
}

export const attachCopilotObserver = options => attachment(ordinary(options));
export const pulseCopilotObserver = (options, ...args) => pulse(ordinary(options), ...args);
export const reportCopilotTerminal = (options, ...args) => terminalReport(ordinary(options), ...args);
export const reportCopilotUsageGap = (options, ...args) => usageGap(ordinary(options), ...args);

/** Each controller operation receives one immutable helper-selected route.
 * The server must independently reobserve the writer and verify that its own
 * instance is still the paired server; these fields alone authorize nothing.
 */
export function managedCopilotTransport({ session, peerHelper }) {
  const target = (route, signal) => {
    if (boundedPath(route?.socket) && positive(route.generation)) {
      return { socket: route.socket, generation: route.generation, signal, session, peerHelper };
    }
  };
  return Object.freeze({
    attach: (route, signal) => attachment(target(route, signal)),
    pulse: (route, receipt, nonce, sequence, signal) => pulse(target(route, signal), receipt, nonce, sequence),
    send: (route, receipt, nonce, report, signal) => terminalReport(target(route, signal), receipt, nonce, report),
    gap: (route, receipt, nonce, reason, signal) => usageGap(target(route, signal), receipt, nonce, reason),
  });
}
