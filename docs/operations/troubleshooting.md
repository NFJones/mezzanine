# Troubleshooting

## Purpose

Diagnose common Mezzanine symptoms with bounded checks, then follow the
canonical owner for configuration, safety, provider, or terminal remediation.

## Prerequisites

Identify the affected pane or session and preserve any useful diagnostic output
before restarting or changing policy.

## Session cannot be found or reattached

Run `mez list`, then select the intended session with `mez attach <session-id>`
or select its control socket with `-S` or `-L`. An existing primary does not by
itself block another one: a session accepts up to 16 attached primaries. If the
session reports that it does not accept another primary, use another session,
request observer access, or detach a primary after confirming the session has
reached its capacity. If a background daemon started by `mez new` failed,
inspect its private `<control-socket>.diagnostics.log` before creating a
replacement session. A foreground `mez serve` reports its diagnostics to the
terminal that started it.

## Agent cannot run a shell command

First inspect `/status` and `/permissions` to distinguish an approval denial,
missing project authority, sandbox failure, and shell-readiness failure. See
[Sandboxing](../safety-and-trust/sandboxing.md) before changing confinement.

In pane shell mode, return the pane to an ordinary shell prompt. Full-screen
applications, password or host-key prompts, and uncertain shell boundaries block
non-interactive agent commands to avoid sending input to the wrong foreground
program. Confirm that `$SHELL` is usable or that `/bin/sh` is available, then
inspect `/status` and the pane-local readiness diagnostic. Do not use a readiness
override merely to avoid an unexplained boundary failure.

Native shell mode runs outside the pane PTY; a full-screen application alone
does not block it. It rejects interactive or stateful shell work instead of
falling back to pane input. Native patches use an in-process filesystem worker
with scoped capabilities and require no shell helper or sandbox launcher.
Inspect their confirmed endpoints and certainty before retrying a failed or
interrupted patch; a partial result can retain committed changes.

## Provider, authentication, or MCP is unavailable

Provider preparation discards obsolete dispatches after a turn stops and
respects human pause before refreshing credentials or discovering MCP tools.
Preparation faults on a live turn fail only that turn with a pane-local
diagnostic; they must not terminate the provider service or detach the session.
An older build reporting `provider preparation model profile is unavailable`
after a turn stops may have hit a stale-dispatch race, not a missing configured
model profile. Preserve the diagnostic and upgrade rather than changing model
settings or credentials solely because of that message.

Run `mez auth status` and verify the selected model with `/model`. Complete the
reported sign-in action rather than treating a partial browser or device flow
as authenticated. For MCP, use `/list-mcp` to inspect a server's enabled,
unavailable, or session-blacklisted state; fix its configured executable,
endpoint, credential reference, or network reachability before retrying.

An invalid, revoked, expired or reused OAuth refresh token fails only the
affected request, not the Mez session. Follow `mez auth login --provider <name>`
for the selected provider, or `mez mcp login <server>` for MCP. The session
suppresses further refresh attempts for the same rejected credential; replacing
it with a successful login lets a new request proceed without restarting Mez.
Other providers, panes and terminal commands remain available. Failed requests
and actions are not replayed, and transient network/server failures do not mark
the credential permanently rejected.

For a named/shared ChatGPT auth profile, use
`mez auth login --provider openai --auth-profile <identity>` (optionally
`--device-code`). This replaces that credential record, not the default OpenAI
record. If an authentication update is already committing in another process,
retry the login or submit a new request after it completes; Mez does not wait
indefinitely on the credential commit lock.
The owning transaction explicitly releases that lock when its scope finishes,
including error cleanup. An unrelated child retaining an inherited descriptor
does not keep a completed authentication update active. Live writers still
exclude other credential updates; refresh-generation safeguards are unchanged.

Refresh workers wait asynchronously for brief credential-update contention. If
that bounded wait expires, a new request can commit the session's retained
rotation without refreshing the old single-use token again. Keep the session
running while retrying; no provider request or action is replayed automatically.

Provider SSE streams require a recognized terminal event such as
`response.completed`, `response.failed`, `response.incomplete`, `[DONE]`, or
Anthropic `message_stop`. If the HTTP peer closes first, Mez treats the EOF as
a retryable transport interruption, discards provisional streamed output, and
uses the actor-owned retry policy. The default is five retries with exponential
backoff capped at 15 minutes. For a daemonized workflow that should wait through
an extended outage, explicitly set `agents.provider_error_retry_unlimited =
true`; `/stop`, cancellation, and runtime shutdown remain effective. Repeated
premature EOF usually indicates an unstable provider, proxy, or network path
rather than a malformed model response.

## Settled outbound preview projection was rejected

This is a local sender-display settlement error, not by itself an OpenAI API
failure or evidence that a message was not sent. A send may already have been
accepted: do not resend it or repeat its action batch to repair the display.

New diagnostics include a fixed `reason=` category and
`outbound_projection_sha256=` value. The reason identifies the first failed
ownership, source, screen-lineage, geometry or rendering-policy check; it does
not contain message content or owner IDs. An accepted unchanged screen is not
a rejection. Genuine stale results still cannot overwrite newer content.
If a send settled before finalization failed, result application retains its
original terminal outcome in canonical context before reporting the error.
Supplied canonical recovery facts survive that error; absent facts stay unknown.
This is evidence retention, not a display-repair retry or a second send.

`mez --version` (also `mez version`) prints the compiled
`outbound-projection-sha256` fingerprint. It hashes the build script and the
projection outcome, projection adapter/apply and outbound settlement source
files, plus a digest of the detached projection, styling and source-copy files
from the `mez-presentation` package. Each package hashes its own
length-delimited paths and bytes. Compare a failure's fingerprint
with the intended build, but do not mistake a newly invoked CLI for the running
daemon. This fingerprint is not a Git commit, whole-executable attestation or
proof of deployment. Do not restart an active session merely to obtain it.

Older builds conflated a successfully accepted identical screen with rejection;
that mismatch was repaired by explicit accepted-unchanged/changed/rejected
outcomes. A historical error without a reason or fingerprint cannot distinguish
that old bug from a genuine later rejection. The original turn-113 runtime
cannot be identified from its package version alone. Likewise, “MAAP recovery:
provenance unavailable” means the counts/disposition are unknown, not that the
correction budget was exhausted. Preserve the original diagnostic before
upgrading, and avoid sharing private transcripts or message payloads.

## Provider persistence settlement timed out

`persistence_timeout` is a local Mezzanine failure, not a provider selection or
network timeout. Check the last observed stage on the affected turn:

- `awaiting_worker`: no executor start was observed. `queue_ms` includes any
  admission or ordering wait, not just time sitting in a queue.
- `worker_running`: the executor started but had not returned. `worker_ms`
  includes any local lock or storage wait.
- `awaiting_actor`: the executor returned but settlement had not been accepted.
  `delivery_ms` is time since executor return, not proof of a committed write.
- `before_continuation_admission`: the original deadline expired before a
  subsequent phase was dispatched. Earlier phases may have committed effects.

Do not replay the failed action batch. Earlier effects may have committed. If
investigating a recurrence, preserve the diagnostic and compare session-local
`show-metrics` snapshots without sharing private transcripts.

For a reuse `/loop`, an unclaimed action phase is withdrawn without executing
it. The loop stops rather than retry the unfinished iteration. An unclaimed
terminal history read is different: the loop can still continue as new work once
the original archive settles. A lost append acknowledgement does not require a
second write: Mezzanine can check the original retired receipt against committed
history. If an issued phase or the archive cannot be verified, start a fresh
conversation instead of retrying the affected history. Preserve the original
archive and its receipts for diagnosis; do not delete or edit them to clear the
fence.

## Project behavior is missing or blocked

Check `mez sandbox trust list` and inspect the project's `.mezzanine` overlay
and `AGENTS.md`. A pending or rejected project overlay is intentionally not
applied; use `mez config layers` to identify the actual layer state. Trusting
it enables eligible project configuration, not approval bypass or host access.
Separately, when both configured scope arrays are empty, a trusted project can
supply the default sandbox read/write root. A deeper rejected or revoked trust
decision withholds that implicit authority but does not remove explicit scopes.
Review both the overlay and effective roots before trusting a project to clear
a blocker.

## Display, width, or copy behavior is wrong

Check the configured terminal profile and `terminal.emoji_width`; use `wide`
or `narrow` to match the host terminal's emoji-cell behavior. Alternate-screen
applications do not contribute normal scrollback, so their copy behavior is
limited to visible content. Consult the terminal reference for supported
compatibility behavior before changing passthrough or profile settings.

## A local attachment refreshes only after input or focus

The built-in Unix attach client uses the standard event socket derived from the
control socket (for example, `session.sock` and `session.event.sock`) only as a
redraw wakeup channel; it still fetches each rendered view over control. If the
event socket is missing or refuses the connection, attachment remains usable,
but an idle client can wait until keyboard, mouse, focus, or resize activity
causes another control step.

Window, configuration, attachment, and overlay changes request a fresh view
without discarding the terminal's known output frame. A `full_redraw_required`
step response describes logical view damage, not physical uncertainty. An
actual terminal resize, explicit invalidating render wakeup, or uncertain
partial output still resets the physical frame before the next presentation.

For `mez serve`, keep the default auxiliary sockets enabled when using the
built-in attach client. `--no-aux-sockets` intentionally disables this wakeup,
and a custom `--event-socket` path is not discovered by `mez attach`. Verify
that the standard derived event socket exists and is owned by the same user as
the control socket.

Hosted sessions created by `mez host serve` also publish the standard derived
event socket. If a direct Unix attachment to a hosted session refreshes only
after input, verify that both the routed control socket and its derived event
socket exist, are owner-private, and are reachable by the attaching user. Iroh
attachments use their independently negotiated event stream instead.

## A remote X11 application does not open locally

Confirm all three opt-ins: the host has `transport.iroh.x11.enabled = true`,
the attachment is an authenticated Iroh primary, and the client used `--x11`
or `--x11-trusted`. Unix and observer attachments cannot own an X11 route. A
legacy peer that does not advertise `x11_forwarding` fails visibly rather than
continuing without forwarding.

On the attaching machine, check that `DISPLAY` names a conventional Unix
socket, constrained XQuartz launchd socket, or TCP X server. TCP hostnames and
addresses, including non-loopback targets, are accepted: Mez resolves the
selected endpoint once before dialing, so verify that it is the intended,
trusted, and reachable X server. Check that `XAUTHORITY` (or the default
authority file) is owner-private, contains an exact `MIT-MAGIC-COOKIE-1` record
for that display, and that `xauth` is installed. Both modes require fresh
X SECURITY authorization generation; `--x11` requests an untrusted credential.
If that operation fails, fix the selected X server or use no forwarding;
do not expect or script a fallback
to trusted mode. `--x11-trusted` also requires the host's explicit
`allow_trusted` policy. It is not an authorization-generation workaround and
can expose other local X applications' input and display contents to remote
applications. Review the [desktop trust boundary](../safety-and-trust/remote-pairing-and-recovery.md#handle-attach-failures-safely)
before using it.

Untrusted setup and cleanup run `xauth` under one finite process-lifecycle
deadline that includes termination and reap. A timeout can leave the X server's
short-lived authorization active until its own expiry, but it does not retain
Mez's private authority directory or keep the attaching client waiting without
bound.
If the operating system rejects a spawn because the executable is temporarily
write-open (`ETXTBSY`), Mez retries only that pre-execution failure with a short
backoff inside the same deadline. Missing/inaccessible executables fail normally;
once a helper starts, wait errors, nonzero exits and timeouts never replay it.
Unavailability includes the numeric OS spawn errno when available, so a missing
executable, access denial or resource failure need not be guessed from a generic
message. It does not include local paths, arguments, authority bytes or helper output.

Only one attachment owns a session's X11 route. A conflict means another
primary currently owns it. Use `--x11-takeover` only for an intentional
replacement. Takeover, detach, transport loss, trust or lease revocation, and
session shutdown close existing streams and both directions of the attaching
client's local X socket, even if the local X server keeps one direction open.
After reattach, restart or reconnect the GUI application so it opens against
the new route credentials.

Run `show-metrics` in the affected attached session and inspect only the
aggregate `[x11 forwarding]` counters: route activity, accepted or rejected
sockets, active streams, and stream outcomes. A session runtime's local
`remote/status` response contains the same `x11` diagnostics plus applied and
configured policy. The persistent-host front door used by a bare `mez remote
status` reports only host Iroh enablement and endpoint identity; it does not
contain session X11 counters. A rising
`sockets_rejected_no_route` count indicates no published owner;
`sockets_rejected_capacity` indicates the configured per-route cap;
`streams_cancelled` covers detach, takeover, revocation, and shutdown of an
owned route; `streams_failed` covers malformed credentials, setup/connect
timeout, and transport failures. `last_failure_stage` identifies the latest
privacy-safe failure class, such as `client_local_connect`,
`client_local_setup_write`, or `host_stream_open`. Every started stream
contributes to exactly one of completed, cancelled, or failed. These
diagnostics intentionally omit cookies, route tokens, local display targets,
authority paths, and X11 bytes.
`authority_repair_pending = true` means logical route ownership has already
been revoked while deferred empty-authority publication is still running or
the private Xauthority file could not be atomically replaced. A brief pending
interval immediately after detach or revocation is expected. If it persists,
repair the session Xauthority directory or storage. A later successful route
publication clears the flag, while `authority_publication_failures` retains the
aggregate failure count. Detach acknowledgement and stream cancellation do not
wait for this durability work.

`worker_failures` counts unexpected X11 relay task failures. Such a failure
revokes only the relay's exact route generation and closes its sibling X11
streams, without stopping PTYs, agents, or control connections. Negotiate a
fresh route to resume forwarding; a late old-generation failure cannot revoke
that replacement. Ordinary malformed setup or transport errors remain local
to the offending stream. Worker diagnostics use fixed reason classes, never
panic payloads.

`service_unavailable = true` with a rising `listener_failures` count means the
session's X11 listener has permanently degraded. Its routes and streams are
retired and new forwarding offers fail closed. Existing pane `DISPLAY` and
`XAUTHORITY` paths stay stable but cannot provide forwarding; start a new
session to recover X11. Mezzanine does not automatically restart this feature
or end healthy session work. A status-command worker panic similarly settles
only its exact refresh with the configured error behavior; pane-provider
diagnostics no longer retain that refresh as pending. Actor ingress loss or
poisoned shared ownership is not an optional-worker failure and remains fatal.

The attaching client also appends the exact local relay error to
`x11-client.diagnostics.log` under Mezzanine's user-private configuration
directory. The file is owner-private, bounded, and local to the attaching
machine; it is not sent to the Mez host. Inspect its latest line when
`last_failure_stage` begins with `client_`.

If `x11.restart_pending` is true, compare `x11.applied` with
`x11.configured`; the applied values govern current route admission. Restart
the daemon to converge them. Reload never enables, disables, or weakens an
existing session proxy in place.

X11/Xwayland socket applications are in scope. Native Wayland, audio, D-Bus,
portals, device forwarding, network-transparent MIT-SHM, and dependable direct
GLX/DRI acceleration are not. Prefer software rendering when an application's
graphics path assumes local shared memory or devices.

## Iroh compression is unavailable or inefficient

Run `show-iroh-status` from the affected remote client. `Codec unavailable`
means that client has no correlated live Iroh connection; `insufficient sample`
means the current connection/codec has not yet carried a complete frame. The
reported compression ratio, bytes saved or expanded, and frame counts aggregate
the active connection's lifetime and reset on reconnect or codec change.
An ALPN failure usually means the peers have no mutually configured codec; keep
`none` in the preference list during mixed-version rollout. Malformed envelope,
decoded-size, or unsupported-codec failures close only that connection; retain
the non-sensitive failure class and do not log payloads or credentials.

For high CPU, compare zstd with LZ4 using `just iroh-compression-bench`. For a
poor ratio or expansion, check the negotiated codec and workload first.
`compression_min_bytes` applies to frame-based `zstd` and `lz4`, not
`zstd-stream` or `lz4-stream`; lowering it cannot tune a streaming connection.
Rollback is `compression_codecs = ["none"]` followed by daemon restart, which
interrupts supervised work. Codec choice can affect latency and CPU, but the
compression ratio is not evidence of direct/relay path quality.

## An Iroh copy does not reach the attaching machine clipboard

Confirm the attachment is a primary and negotiated event-stream version 2 or 3
with the explicit `client_clipboard_write` capability. Observers, version-1
peers, and legacy fallback sessions intentionally retain server-only copy
behavior.
The attaching client, not the server, selects `terminal.clipboard_copy_command`;
verify that the local command exists and can access the client desktop session.
Linux clients try `wl-copy`, `xclip`, and `xsel` by default, while macOS clients
try `pbcopy`. WSL clients first try Windows PowerShell `Set-Clipboard` with
explicit UTF-8 stdin decoding so the destination is the Windows host clipboard.
If Windows executable interoperability is disabled, configure an explicit
`terminal.clipboard_copy_command` or restore interoperability. Headless sessions
may have no usable provider.

Server-host commands, including explicit `copy-selection` and clipboard paste,
use the session proxy's `DISPLAY` and `XAUTHORITY` when X11 forwarding is enabled.
This binding survives clipboard configuration reload and does not change the
attaching client's environment. A live authorized X11 route is still required;
enabling the proxy alone does not provide access to a desktop. Copy helpers run
in the background and unsuccessful helpers fall through to the next command.
Acceptance means queued work rather than confirmed clipboard delivery; a helper
that remains alive to own an X11 selection is not killed just for staying alive.

Clipboard writes are best-effort and bounded to 8 MiB. A local provider failure
does not undo the server internal paste buffer, and it does not interrupt
rendering or input. With an active client clipboard route, server-host
clipboard commands are intentionally suppressed for copy-mode and mouse text
selections; they resume for sessions without a negotiated route. Troubleshoot
with payload-free
version, capability, provider availability, and failure-class information;
never copy clipboard contents into logs or diagnostics. Clipboard reads and
remote paste are not part of the Iroh client clipboard feature.

## Related pages

- [Lifecycle, detach, and recovery](lifecycle-detach-and-recovery.md)
- [Configuration](../configuration/README.md)
- [Safety, trust, and security](../safety-and-trust/README.md)
- [Manual reference](../reference-manual/README.md)

## Next step

If these checks do not identify a safe remediation, preserve the bounded
diagnostics and report the observed symptom, command, and result to the
maintainer or operator responsible for the affected environment.
