/** Bounded exchange with the installed route-only helper. A selected socket
 * is routing data, not authority: the extension must still check the connected
 * peer and obtain a new observer receipt through its own Unix connection.
 */
import { spawn } from "node:child_process";
import { lstatSync } from "node:fs";
import { isAbsolute } from "node:path";

// The fixed helper emits exactly one of these canonical shapes. Anchored
// parsing rejects duplicate keys, trailing frames, and private extra fields.
export function decodeCopilotPairingRoute(raw) {
  if (raw === '{"status":"not-managed"}\n') return Object.freeze({ status: "not-managed" });
  if (raw === '{"status":"waiting"}\n') return Object.freeze({ status: "waiting" });
  const match = /^\{"generation":([1-9][0-9]{0,15}),"socket":("(?:[^"\\]|\\.)*"),"status":"paired"\}\n$/.exec(raw);
  // JavaScript's $ can also match before a final newline; require full input.
  if (!match || match[0].length !== raw.length) return;
  try {
    const socket = JSON.parse(match[2]), generation = Number(match[1]);
    if (!Number.isSafeInteger(generation) || !isAbsolute(socket)
        || Buffer.byteLength(socket) > 4096 || /\p{Cc}/u.test(socket)) return;
    return Object.freeze({ status: "paired", socket, generation });
  } catch { /* invalid route */ }
}

/** Return a route or a typed neutral disposition. Missing/invalid evidence
 * produces no route; callers must not reinterpret it as ordinary pane routing.
 */
export async function resolveCopilotPairingRoute(helper, signal) {
  if (signal?.aborted || typeof helper !== "string" || !isAbsolute(helper)
      || Buffer.byteLength(helper) > 4096 || /\p{Cc}/u.test(helper)) return;
  try {
    const executable = lstatSync(helper), uid = process.geteuid?.();
    if (!Number.isInteger(uid) || !executable.isFile() || ![uid, 0].includes(executable.uid)
        || (executable.mode & 0o022) !== 0 || (executable.mode & 0o111) === 0) return;
    const association = process.env.MEZ_PAIRING;
    if (association !== undefined && Buffer.byteLength(association) > 4096) return;
    return await new Promise(resolve => {
      const bytes = Buffer.alloc(8448);
      let child, timer, size = 0, done = false;
      const finish = result => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", cancel);
        if (child && child.exitCode === null && child.signalCode === null) {
          try { child.kill("SIGKILL"); } catch { /* only the owned helper */ }
        }
        child?.stdout?.destroy();
        bytes.fill(0);
        resolve(result);
      };
      const cancel = () => finish();
      signal?.addEventListener("abort", cancel, { once: true });
      timer = setTimeout(cancel, 4000);
      try {
        child = spawn(helper, ["copilot-pairing-route"], {
          shell: false, stdio: ["ignore", "pipe", "ignore"],
          env: association === undefined ? {} : { MEZ_PAIRING: association },
        });
        child.once("error", cancel);
        child.stdout.on("error", cancel);
        child.stdout.on("data", chunk => {
          if (done || size + chunk.length > bytes.length) { cancel(); return; }
          chunk.copy(bytes, size);
          size += chunk.length;
        });
        child.once("close", code => {
          if (done || code !== 0) { cancel(); return; }
          try {
            finish(decodeCopilotPairingRoute(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(0, size))));
          } catch { cancel(); }
        });
      } catch { cancel(); }
    });
  } catch { /* helper unavailable */ }
}
