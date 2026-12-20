/** Select the observer path before importing the vendor SDK. The installed
 * extension owns SDK loading after selection; this module grants no admission.
 */
import { resolveCopilotPairingRoute } from "./copilot_pairing.mjs";

/** Return only a confirmed startup choice. A refused helper, malformed reply,
 * or missing native evidence cannot activate the ordinary pane route. The
 * supplied predicate checks hints only and must not open a socket or join SDK.
 */
export async function selectCopilotStartup({ peerHelper, ordinaryConfigured, signal } = {}) {
  const route = await resolveCopilotPairingRoute(peerHelper, signal);
  if (signal?.aborted) return;
  if (route?.status === "waiting" || route?.status === "paired") return route;
  if (route?.status === "not-managed" && ordinaryConfigured?.() === true) return route;
}
