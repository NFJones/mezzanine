/** Owned Copilot extension. Vendor policy controls loading and trust; the
 * classic startup callback alone owns enrollment. This entry observes only
 * live metadata from the existing SDK session.
 */
import { randomBytes } from "node:crypto";
import { attachCopilotObserver, pulseCopilotObserver, reportCopilotTerminal,
  reportCopilotUsageGap, copilotRoutingConfigured, managedCopilotTransport } from "./copilot_extension.mjs";
import { createCopilotPulseLifetime, createCopilotStartupAttachment } from "./copilot_lifetime.mjs";
import { startManagedCopilotObserver } from "./copilot_managed.mjs";
import { resolveCopilotPairingRoute } from "./copilot_pairing.mjs";
import { selectCopilotStartup } from "./copilot_startup.mjs";
import { createCopilotUsageReporter } from "./copilot_usage.mjs";
import { peerHelper } from "./peer_helper.mjs";

let observer, lifetime, startup, usage, managed;
let stopped = false;
function stop() {
  stopped = true;
  startup?.stop();
  lifetime?.stop();
  usage?.stop();
  managed?.stop();
}

async function startOrdinary(session, hints) {
  const options = Object.freeze({ ...hints, session: session.sessionId, peerHelper });
  const nonce = randomBytes(32).toString("hex");
  usage = createCopilotUsageReporter({
    send: report => reportCopilotTerminal(options, observer, nonce, report),
    gap: reason => reportCopilotUsageGap(options, observer, nonce, reason),
    setTimeout, clearTimeout,
  });
  session.on("session.shutdown", stop);
  if (stopped) return;
  session.on("assistant.usage", event => usage.observe(event));
  if (stopped) return;
  startup = createCopilotStartupAttachment({
    attempt: () => attachCopilotObserver(options), now: () => performance.now(),
    setTimeout, clearTimeout,
  });
  observer = await startup.ready;
  if (!observer || stopped) return;
  const original = observer;
  lifetime = createCopilotPulseLifetime({
    send: async sequence => {
      const reply = await pulseCopilotObserver(options, original, nonce, sequence);
      if (reply?.observed === false && reply.terminal === true) usage.stop();
      else if (!stopped) usage.acknowledgePulse(reply, sequence);
      return reply;
    },
    setInterval, clearInterval,
  });
  await lifetime.ready;
}

try {
  const hints = { mez: process.env.MEZ, pane: process.env.MEZ_PANE };
  const initial = await selectCopilotStartup({ peerHelper,
    ordinaryConfigured: () => copilotRoutingConfigured(hints.mez, hints.pane) });
  if (initial) {
    const { joinSession } = await import("@github/copilot-sdk/extension");
    const session = await joinSession({});
    if (initial.status === "not-managed") await startOrdinary(session, hints);
    else managed = startManagedCopilotObserver({ session, initial,
      resolveRoute: signal => resolveCopilotPairingRoute(peerHelper, signal),
      ...managedCopilotTransport({ session: session.sessionId, peerHelper }),
    });
  }
} catch { stop(); /* unavailable observation stays neutral and private */ }

// Ordinary selectors are not authority; managed receipts stay private to their lifetime.
export { observer, lifetime };
