# Mezzanine control JSON-RPC reference

## Purpose

Describe the implemented `mezctl/2` independent-primary endpoint, the
`mezctl/3` persistent-host front door, and the unsupported `mezctl/1`
predecessor. This page summarizes the implementer contract; the [control
endpoint in `SPEC.md`](../../../SPEC.md#13-control-endpoint) is normative.

## Version 2 cutover contract

`mezctl/2` allocates a fresh non-resumable client ID for every attachment and
supports at most 16 equal-authority attached primaries. Each primary owns
independent navigation and transient presentation. One layout owner controls
canonical PTY geometry. V2 initialization returns the exact client and
advertises `multiple_primaries`, `client_local_focus`, `layout_owner`, and
`client_bound_events`; v2 session state reports primary IDs/count/capacity,
owner, canonical size, and caller-relative navigation rather than singular
primary/focus fields.

V2 removes `session/attach` and `client/select_primary`. `client/detach`
defaults to the exact caller, and `client/set_layout_owner` atomically targets
another attached interactive primary. A v2 server rejects requested version 1
with `unsupported_version`.

V2 event delivery binds every stream to an exact initialized client. Shared
events target all primaries, private presentation events target one client,
and observers receive only their source primary's live session view at or after
the attachment cutoff. Snapshot payload v5 persists shared topology, canonical size,
and landing navigation, but never live clients, owner, event credentials, or
transient presentation.

## Transport, framing, and initialization

Control request decoding rejects duplicate object keys at every nested level,
including escaped aliases, before method/producer selectors are interpreted or
parameters canonicalized. Valid unique JSON retains ordinary value semantics;
errors omit raw keys/values and parser excerpts. Ordinary enrollment also checks
its original metadata directly before reserving native work. Pi observation keeps
valid original parameter bytes for typed bounds; ambiguous nested fields reject
at the common boundary rather than being overwritten.

### Base transports and Iroh event streams

The implemented transports are a user-private Unix-domain socket and the
opt-in Iroh adapter. Unix clients use peer credentials and the private socket
path. TCP is only an optional transport contract in `SPEC.md`, not an
implemented listener or CLI switch: current control capabilities advertise
`tcp: false`. The spec's loopback-default and bearer-token requirements for a
future TCP adapter do not enable TCP in this implementation.

The async Unix session listener checks kernel peer UID before parsing or
allocating client state. Owner mismatch and explicitly connection-local
credential-read failures close only that accepted stream; subsequent native
same-owner clients, the actor, and existing panes remain available. Rejected
streams reserve no active connection slot or primary/disconnect authority.
Diagnostics use a saturating refusal count and fixed `owner-mismatch` or
`credential-read` category, emitted at powers of two rather than once per peer.
No raw errors, UIDs, descriptors, paths, or request bodies are reported. An
unsupported or invalid credential facility, or an unclassified authentication
infrastructure error, still fails the essential listener closed. Repetition of
peer-local refusals does not change their scope. Recoverable credential reads
are limited to connection reset/abort, not-connected, broken-pipe, and unexpected
EOF errors; permission, resource, interrupted, or unknown API errors do not
silently disable authentication. This boundary does not change
spawned connection-result isolation, reaping, or exact client teardown.

The opt-in Iroh adapter uses ALPN `mezzanine/transport/1` and carries bounded
control frames on exactly one long-lived, client-opened bidirectional control
stream. The server accepts no client-opened unidirectional streams and lowers
each connection to one concurrent bidirectional control stream. Primaries
attempt event-stream versions `5 → 4 → 3 → 2 → 1`; observers attempt
`5 → 4 → 3 → 1`. Unix and non-negotiating Iroh clients use version 1.
Downgrade occurs only for the structured unsupported-event-version result or
the exact legacy equivalent, never for authentication, authorization,
malformed initialization, transport, or post-initialization failures.
Plaintext event frames distinguish incomplete input from permanent framing
errors: malformed complete frames terminate reception immediately, without
waiting for EOF or idle timeout or skipping bytes to reach a later event.
After the initialize response is flushed, the server may open one unidirectional
stream with the exact preface `mezzanine/events/1\n`, `mezzanine/events/2\n`,
`mezzanine/events/3\n`, `mezzanine/events/4\n`, or `mezzanine/events/5\n`,
matching the negotiated version. Event-stream versions are independent of the
`mezctl/2` or `mezctl/3` control version and compression ALPN. Version 3 is the
boundary for pushed rendered-state updates. A primary or observer v3–v5 stream
sends an authoritative `render/snapshot` immediately after its preface and
sends revisioned render updates for later actionable presentation changes.
Each snapshot contains a stream-local revision, `event_cutoff`,
`invalidate_output`, and a complete exact-client `RenderedClientView`. The
client validates the entire frame, including its negotiated role, before
replacing its retained logical view and then reuses the normal local ANSI
differential renderer. Later non-invalidating updates may use
`render/delta` with `base_revision`, a greater `revision`, complete non-row view
metadata, and unique whole-row text/style replacements. The framed
`terminal/step` path publishes an exact-client render invalidation for
presentation changes not represented by an inline view. In particular,
pane-local agent-prompt edits have no PTY echo and therefore wake the pushed
render stream directly instead of waiting for unrelated output or status
activity.

The server retains the last successfully flushed complete view, suppresses
identical views, and sends
a snapshot when the base is unsafe, geometry or row count changes, output must
be invalidated, or the uncompressed delta is not smaller. The client validates
and reconstructs the complete candidate atomically; a stale or malformed delta
fails the stream without partially changing retained state, and reattachment
begins with a fresh snapshot.

Version 4 retains the v3 pushed-render contract and adds bounded fragmentation.
A complete framed `render/snapshot` or `render/delta` larger than 512 KiB may
be replaced by ordered `render/chunk` notifications. Each chunk carries the
target revision, zero-based contiguous index, total chunk count, total
encoded-frame bytes, and base64 data. A transfer is limited to 8 MiB and 16
chunks. Reject unnegotiated, interrupted, out-of-order, oversized, or incomplete
transfers; validate the reassembled original frame atomically before changing
retained state. A frame exceeding 8 MiB produces a visible bounded-transfer
error, not a bypass of the limit.

Version 5 retains v4 snapshots, whole-row deltas, and fragment bounds, and may
send `render/sparse` when its complete decoded framed candidate is strictly
smaller than both a whole-row delta and a snapshot. It carries `kind: "sparse"`,
exact `base_revision`, greater `revision`, `event_cutoff`,
`invalidate_output: false`, unchanged `line_count`, a `view` map of changed
non-row metadata, a `remove` array of deleted metadata keys, and unique
in-range `rows`. Each row has an index and at least one of `line` or
`style_spans`; omitted row fields retain their base values. Omitted metadata
retains its base value, explicit null replaces it, and `remove` deletes it.
Role and row arrays cannot be changed through metadata or removal. Reject
stale bases, invalid keys, duplicate/out-of-range rows, malformed text/styles,
or invalid reconstructed views without changing the retained revision or view.
Sparse frames are never sent on v3/v4 streams; fragmented sparse frames use
the same v4 atomic transfer bounds. Selection compares decoded framed bytes,
not compressed wire savings, and speculative candidates must not advance
stateful codec history.

Logical recomposition and physical terminal-output-cache validity are separate.
An ordinary pane, window, configuration, overlay, layout, or presentation
change—and a snapshot selected only because it is more efficient than a
delta—preserves the attached client’s retained output frame. The client uses
that frame as the normal ANSI differential-rendering base. `invalidate_output`
is reserved for physical uncertainty such as first presentation, the exact
client’s resize, decoder recovery, or uncertain partially committed output.

Observer push ownership is two-sided for compatibility. The observer client
opts in with `client.metadata.pushed_render_updates: true`, and the server
confirms support with `capabilities.features.pushed_render_updates: true`.
When either signal is absent, observer v3–v5 remains notification-plus-fetch.
Primary v3–v5 push ownership remains version-defined.

The first render update is sent immediately. Only one encoded render update is
written at a time; while that write is backpressured, the runtime retains
bounded redraw triggers rather than rendered frames. After the write completes,
it drains all currently ready event slices and exact-client render
invalidations, renders latest state once, and computes from the last
successfully flushed base. Unsafe or safety-bound trigger ranges force an
invalidating snapshot, while failed writes do not advance revision/base state.
This is latest-state backpressure coalescing, not timer-based batching.
The client continues consuming and presenting authoritative v3–v5 updates while a
primary `terminal/step` acknowledgement is outstanding, so the independent
render stream is not held behind the control RTT. The control response remains
the ordered mutation acknowledgement and is still awaited exactly once.
Presentation advances in bounded output passes: an incomplete or backpressured
terminal frame cannot prevent acknowledgement polling or capture of follow-on
stdin. Captured input remains buffered until the preceding acknowledgement is
decoded, preserving stop-and-wait mutation ordering without leaving keystrokes
stuck behind physical-terminal output.
The event decoder continues applying revisioned render updates in order
while presentation is busy, but its handoff is latest-state rather than an
eight-frame FIFO. It keeps one consumer-visible wakeup and one decoder-local
coalesced wakeup, carries any skipped output invalidation onto the newest
complete frame, and lets the terminal adapter finish an already-started ANSI
frame before presenting only that newest deferred view. Sustained pane-buffer
or pager scrolling therefore does not replay every reconstructed viewport.
Connection-local status exposes content-free coalesced-trigger, suppressed
update, snapshot-fallback, maximum-ready-depth, and render-write-wait metrics.

Each observer v3–v5 stream renders with terminal dimensions retained for that
exact authenticated observer. `terminal/resize` updates only the caller's
observer geometry and triggers an exact-client pushed render; it cannot mutate
primary geometry, another observer, or canonical pane layout. Version 2 is
primary-only; primary versions 2–5 support negotiated client-local
clipboard writes, while observer streams do not. Setup, idle operation, writes,
and teardown are bounded; wrong ALPNs, excess streams, malformed frames,
stalled setup, and one failed connection are isolated from later clients and
from the Unix listener.

X11 forwarding is negotiated only by an authenticated Iroh primary through an
optional version-2 `x11_forwarding` initialize offer. The offer contains the
requested `untrusted` or explicitly policy-gated `trusted` mode, exact
`MIT-MAGIC-COOKIE-1` protocol name, a random 16-byte fake cookie encoded as
base64, and an explicit takeover flag. Success advertises
`capabilities.features.x11_forwarding` and returns the exact mode, a nonzero
session-local generation, and a random route token. It never returns the real
local cookie, local display target, or local authority path. Unsupported peers,
policy denial, ownership conflict, malformed metadata, or trust-mode changes
fail initialization visibly without retrying without X11 or falling back to
trusted mode.

Each accepted server proxy socket maps to one server-opened bidirectional Iroh
stream on the exact owning control connection. Its raw fixed 56-byte preface
contains `MZX11STR`, version 2, seven zero reserved bytes, the generation as a
big-endian `u64`, and the 32-byte route token. The preface is excluded from
compression history and accounting. The server validates the fake cookie; the
client validates the preface, decodes one identity/reset setup record, rewrites
only that cookie to its client-local real value, and connects to the selected
pre-resolved X endpoint.

After the preface, `none` preserves raw X11 bytes, version-2 codecs use `MZC2`
records, and version-3 codecs use compact streaming records. The setup request
is one identity record that cannot seed reusable compression history. Later
reads become immediately flushed records of at most 64 KiB. Each direction and
X11 stream has independent codec state. X11 records use neither JSON,
Content-Length, nor event framing, and malformed records fail only their X11
stream. Successful X11 records are included in the owning connection's
aggregate compression metrics.

The server's one client-opened bidirectional control-stream limit remains
unchanged. Only a successfully negotiated client grants bounded credit for
host-opened X11 streams. One generation-fenced route owner is bound to the
session, attached client, authenticated endpoint and principal, and exact Iroh
connection. Explicit takeover invalidates the old authority and cancels its
streams before publishing a new generation. Detach, transport loss, trust or
lease revocation, and session shutdown perform the same exact-generation
cleanup. Reattach preserves the remote `DISPLAY` and `XAUTHORITY` paths but
rotates credentials and does not migrate existing X connections.

A terminal request that reports `session_terminated = true` is flushed before
the connection-owned X11 route is revoked and before terminal lifecycle state
is published to service supervision. This response fence is drop-safe: write
failure, transport loss, or task cancellation still releases teardown rather
than leaving the session services alive indefinitely.

### Iroh compression

Schema v71 defines two compressed application-framing ALPNs:
`mezzanine/transport/2/zstd` and
`mezzanine/transport/2/lz4`. This is not Iroh or QUIC compression. On either
ALPN, each complete existing control or event frame is independently wrapped
in a fixed 16-byte `MZC2` envelope containing flags, an encoded length, and the
exact decoded length. Unknown flags, non-zero reserved bytes, zero or excessive
lengths, truncation, trailing bytes, decode failures, and decoded-length
mismatches are protocol errors local to the offending connection. A frame
below `compression_min_bytes`, or one whose compressed representation would
expand, uses an identity v2 envelope without changing the negotiated codec.

`control/initialize` requests and responses, including invitation-issued
`device_credential` values, must use identity envelopes. Compression becomes
eligible only after successful initialization has been flushed. Clients choose
configured codecs in order and may try another ALPN only after connection or
ALPN failure before opening a stream or writing initialization data. They must
never downgrade or replay after application bytes have been sent. The selected
codec is immutable for the connection and applies to later control frames in
both directions and to event frames after the unchanged event-stream preface.

Schema v75 adds two opt-in stateful ALPNs:
`mezzanine/transport/3/zstd-stream` and
`mezzanine/transport/3/lz4-stream`. Each control direction owns a fresh codec
context after its raw initialization frame, and the event stream owns another
fresh context after its raw preface. Zstandard is limited to a 64 KiB window;
LZ4 retains at most 64 KiB of linked history. Every complete inner
Content-Length frame is carried in one compact record with encoded and decoded
lengths and is codec-flushed and Iroh-flushed immediately. Records containing
credentials, tokens, invitations, passwords, secrets, or clipboard effects
are sent as identity reset records, clearing history before and after the
payload. Contexts are never shared across direction, stream, connection,
client, or reconnect. `compression_min_bytes` does not bypass a stateful codec
because doing so would desynchronize encoder and decoder history.

Each connection maintains non-sensitive application-frame counters for wire
bytes, decoded bytes, compressed frames, and identity frames. The status sampler
publishes only interval deltas for the exact initialized client and resets its
baseline with the connection-local codec context. A zero-frame interval is
insufficient data. Decode, limit, unsupported-codec, and malformed-envelope
failures remain connection-local and diagnostics must identify only the failure
class, never credentials, topology, payload bytes, or payload-derived samples.

### Iroh authentication and connection lifecycle

An Iroh endpoint ID proves possession of a transport key only; it grants no
Mezzanine authority by itself. Before any other method, the peer must call
`control/initialize` for role `primary` or `observer` with either a single-endpoint-use
`extension:iroh_invitation` token or an endpoint-bound
`extension:iroh_device` credential. Agent and automation initialization are
rejected on this remote pairing path. Invitation initialization returns an
endpoint-bound `device_credential`; the client persists it only after
successful initialization and uses `extension:iroh_device` on reconnect. If
the initialize response or local profile save is lost, the same authenticated
endpoint may retry that invitation until expiry and receives the same
credential without creating another trust record. Another endpoint cannot
resume the redemption.

For graceful one-shot control, the client finishes its send half after the
final request, reads exactly the final framed response, drains response EOF,
and waits boundedly for acknowledgement before closing. The server finishes its
response half and likewise waits boundedly before connection teardown. Abrupt
EOF, reset, decode, dispatch, write, and flush failures run the same idempotent
connection-disconnect cleanup, so a detach-on-disconnect primary is removed at
most once. One-shot administrative clients request that cleanup, but the server
arms it only when the connection creates the primary. Reusing a same-named
interactive primary does not transfer its ownership to the one-shot request.
Neither side silently replays an application request after an ambiguous
failure.

Routed initialization retains exact attachment cleanup from actor response
creation through response delivery and control-loop handoff. Early errors or
cancelled futures transfer teardown to the actor's cancellation queue, not an
untracked background task. The exact X11 route is invalidated before bounded
cleanup acknowledgement. A failed acknowledgement does not prove detachment.
Committed session creation remains idempotently reusable after response loss;
attachment cleanup does not delete that session or replay input.

Interactive Iroh attach retains that initialized stream instead of opening a
stream per request. The client serializes each resize, `terminal/step`, and
`terminal/view` operation behind exactly one response before sending the next
operation. Orderly event-stream FIN ends the receiver even while control stays
live. Clean EOF yields one disconnect; incomplete frames or render-fragment
transfers yield a terminal error. Clipboard-transfer expiry is nonterminal
housekeeping, and dropping the presentation consumer releases the receiver.
Both per-session and host-routed servers supervise the event worker alongside
live control. Required event-stream loss ends only that attachment with exact
disconnect/X11 cleanup. Worker errors, peer stop, panic classification (without
panic payloads), and teardown deadlines remain visible; sibling connections and
the shared session stay live. Failed writes do not advance render bases or receipts.
Iroh view and presentation-acknowledgement RPCs use the effective request timeout
for the entire write, flush, and response wait, not one budget per phase. A
timeout leaves the outcome unknown and ends attachment through existing
terminal and transport cleanup; it does not replay the request or confirm a
receipt. An empty presentation-ID set sends no acknowledgement RPC. Unix primary
attachment retains its existing policy without a supplied RPC deadline.
Unix and legacy Iroh v1 and v2 event streams carry authorized
`event/*` notifications that wake the client to request a fresh rendered view.
The bound Unix stream can also carry a non-durable owner-scoped
`render/wakeup` notification. Its `invalidate_output` flag tells the client
whether to discard its physical-output diff base before that view pull; live
pane-divider drags set it to `false`. Version 3 additionally carries
authoritative `render/snapshot` and `render/delta` notifications, which the
client renders without steady-state view fetches; v4 adds `render/chunk` and
v5 adds `render/sparse`. No event-stream version
carries terminal input or control responses. Terminal input is non-replayable:
after a write, read, timeout, reset, or connection failure that leaves its
outcome ambiguous, the client must fail visibly, close the channel, and require
reattach without retrying buffered input.

### Control framing and initialization

Each stream frame is UTF-8 JSON preceded by this ASCII header block. The
decimal `Content-Length` is the JSON body's octet length.

```text
Content-Length: <decimal-octet-length>\r\n
Content-Type: application/vnd.mezzanine.control+json; version=1\r\n
\r\n
```

Unknown headers are ignored. Missing, invalid, negative, or oversized lengths
are rejected. Headers have a separate 8192-byte maximum including the final
`\r\n\r\n`. Unterminated or over-budget headers fail before Iroh bridge raw
forwarding, also during stateful compression initialization. Bodies and later
buffered frames do not count toward this header budget.
The body is a JSON-RPC 2.0 request, response, or notification:

- Requests contain `jsonrpc: "2.0"`, a non-null string or integer `id`, a
  `method`, and optional object `params`.
- Notifications contain `jsonrpc: "2.0"` and `method`, but no `id`.
- Responses repeat the request ID and contain exactly one of `result` or
  `error`.

Unless an outer transport has already authenticated and negotiated a version,
the first request is `control/initialize`.

Terminal descriptors and `client_size` geometry require positive axes no larger
than 4096 cells each and a product no larger than 262144 visible cells. Excessive
sizes are rejected before attachment, layout mutation, PTY resize scheduling, or
screen allocation. The same safety budget applies to local/direct screen APIs
and restored geometry; dimensions are not silently clamped.

```json
{"jsonrpc":"2.0","id":1,"method":"control/initialize","params":{"client_name":"example-ui","client_version":"1.0.0","requested_version":2,"requested_role":"primary","event_stream_version":1,"client":{"name":"example-ui","requested_role":"primary","interactive":true,"terminal":{"columns":120,"rows":40,"term":"xterm-256color"}},"authentication":{"mechanism":"peer_credentials"}}}
```

The implemented direct-session endpoint accepts `mezctl/2`. The persistent
host front door accepts `mezctl/3` and adds an explicit `session_intent` before
any connection is bound to a session. Its `host_only` authentication path is
implemented; session-routing intents are completed by the host router:

| Intent | Target and idempotency contract |
| --- | --- |
| `create` | Omit `session_target`; require a non-empty client-generated `idempotency_key`. |
| `attach` | Require exactly one `session_target`; omit `idempotency_key`. |
| `default` | Omit both fields and select an existing attachable default; never create. |
| `resolve_or_create` | Omit `session_target`; require a non-empty client-generated `idempotency_key`; atomically select the principal's attachable default or create an authorized lease-backed session. |
| `host_only` | Omit both fields and expose only authorized host methods; never resolve or create a session. |

Every v3 initialize request includes one intent. V2 requests omit the v3
fields, and a direct session endpoint rejects v3. The host authenticates and
authorizes the paired device before target lookup, lease reservation, runtime
allocation, or session disclosure. `host_only` returns null `session` and
`lease` and permits no session method. After successful session routing, the
connection is permanently bound to one session actor and later targets must
continue to match it.

Create idempotency is scoped to the authenticated host principal and normalized
creation inputs. Replaying the same key returns the committed lease/session;
reusing it with different inputs is a conflict. Pairing, invitation redemption,
profile checks, and host administration use `host_only`, so those operations
cannot accidentally provision a session.

The local host administration RPC catalog is `host/get`, `host/shutdown`,
`host/reconcile`, `host/session/list`, `host/session/create`, and
`host/session/resolve`. The remote `host_only` path advertises only methods
granted to the authenticated principal; its implemented remote operations are
`host/session/list` and `host/session/kill`. Remote kill requires separately
granted force-kill authority, `force=true`, an idempotency key, and an explicit
target. The lease catalog is `lease/list`, `lease/get`, `lease/release`,
`lease/revoke`, and `lease/gc`. Local Unix
administration is authoritative by default; remote attach/create authority
never implies lease administration. Lease targets may be exact lease IDs,
session IDs, or unambiguous names. Active release/revoke requests require
`terminate=true`; GC is a preview unless `apply=true` and can remove only
released, revoked, or failed tombstones. Results omit create idempotency keys
and creation fingerprints. Configured audit logging records the local host
administrator, method, outcome, lease identity, and generation without request
reasons, credentials, or other secret-bearing fields.

The result contains `selected_version`, a secret-free `server` identity, the
granted role, negotiated `capabilities`, the attached `client`, and `session`
state. Version 3 additionally returns a secret-free `host` summary and a
`lease` summary when session-bound; `host_only` returns null `lease`, `session`,
and `client` values. Observer initialization attaches a read-only client
immediately. Capabilities list available methods, event types, roles,
transports, limits, and feature flags. Treat this advertised set—not this
page—as the available surface for the connection.

A successful invitation redemption adds `device_credential` to the initialize
result. The invitation is not consumed until ordinary initialization can
succeed, so malformed client data, role conflicts, or version errors leave it
reusable. After redemption, only the same authenticated endpoint may repeat
that initialize until invitation expiry; the server returns the same credential
and reuses the same trust record so response loss or client profile-save failure
is recoverable. This idempotency applies only to pairing initialization, not to
subsequent application requests. Reconnect with the returned credential and
the same authenticated endpoint ID. Credentials are matched to their exact
trust record and bound to the current server endpoint identity and role ceiling;
wrong endpoints, bad proofs, revoked historical credentials, server identity
replacement, and role escalation fail closed. Redeeming a valid new invitation
for an endpoint with active trust atomically revokes the previous record as
superseded and activates the replacement; initialization rollback restores the
previous record. Re-pairing a revoked endpoint likewise creates a new active
record without allowing old history to shadow it. Never log or copy invitation
or device credentials into diagnostics.

## Roles, authorization, and idempotency

Requested roles are `primary`, `observer`, `agent`, and `automation`. Under
v1, one interactive primary owns terminal input. Under v2, every attached
primary may submit actor-ordered input against its own navigation, while only
the layout owner's resize changes canonical geometry. A primary request always
requires a verifiable interactive terminal; a client descriptor alone is not
sufficient when the transport does not trust that assertion.

Authoritative resizes validate every window before updating client descriptors
or canonical geometry. Rejected requests and identical retries leave layout,
ownership, revisions, and resize effects unchanged. Explicit ownership transfer
and restored-layout loading use the same failure-atomic boundary. On automatic
owner election, a replacement terminal too small for the split trees retains
the previous canonical geometry; the departed client still detaches and the new
owner can submit a valid resize later. Post-commit PTY I/O errors are separate
from domain rejection and do not promise cross-process rollback.

Observer initialization immediately creates an attached read-only `observer`
bound to the current layout-owner primary. It fails with `conflict` and leaves
no client residue when no layout owner is attached. Observers receive only
rendered views and permitted events at or after their attachment cutoff, may
detach themselves through `client/detach`, and cannot mutate the session.
Primary-only operations fail with `not_primary` or `forbidden` for other callers.
Agent calls remain subject to the active permission policy.

Every non-idempotent mutation requires an `idempotency_key` in its params.
Results are replayed for a repeated key with the same caller, method, and
parameters; reuse with changed method or parameters is a `conflict`. This is
method-specific, not a requirement to add a key to every non-read-only call.
Read-only methods and connection operations with schemas that omit the key
must not receive it. `control/initialize` uses the intent-specific rules above;
`control/shutdown` takes no params, and `control/cancel` accepts only
`request_id`. Current cancel dispatch validates a string `request_id` and
returns `{"cancel_requested":false}`; it does not cancel an in-flight request.

## Errors and common objects

Use standard JSON-RPC parse, invalid-request, method-not-found,
invalid-params, and internal-error codes for JSON-RPC failures. Application
errors use `-32000` through `-32012` with `error.data.mezzanine_code`:

| Code | Stable name |
| ---: | --- |
| -32000 | `internal_error` |
| -32001 | `unauthorized` |
| -32002 | `forbidden` |
| -32003 | `unsupported_version` |
| -32004 | `invalid_state` |
| -32005 | `not_found` |
| -32006 | `conflict` |
| -32007 | `not_primary` |
| -32008 | `policy_denied` |
| -32009 | `approval_required` |
| -32010 | `timeout` |
| -32011 | `rate_limited` |
| -32012 | `cancelled` |

All params and results are objects. IDs are opaque. Time values are RFC 3339
with an offset. Undefined fields belong under `extensions`. Target objects use
one unambiguous identity form: exact IDs take precedence, indexes are
non-negative, ambiguity is `conflict`, and a missing object is `not_found`.
`SessionTarget` selects exactly one `session_id`, `name`, or `default: true`;
`WindowTarget`, `PaneTarget`, and `AgentTarget` refine those identities as
defined in the [normative target contract](../../../SPEC.md#13-control-endpoint).

State results use versioned objects such as `SessionState`, `WindowState`,
`PaneState`, `LayoutState`, `AgentState`, `ApprovalState`, `SnapshotState`, and
MCP server/tool state. State records include opaque `id` and `version`; clients
must preserve unknown extensions and refetch rather than reconstructing state.

## Current version 2 method catalog

This table summarizes the direct-session `mezctl/2` surface. “RO” means
read-only and naturally idempotent. Mutation methods have method-specific
`idempotency_key` requirements; connection operations are not blanket keyed
mutations. Use only fields accepted by the method's parameter schema; the
capabilities advertise availability, not those schemas. The parameter and result
object schemas are specified in the [baseline method table in
`SPEC.md`](../../../SPEC.md#13-control-endpoint). The unsupported v1
predecessor additionally exposed `session/attach` and `client/select_primary`;
v2 removes those methods and adds `client/set_layout_owner`.

| Namespace | Methods | Access and purpose |
| --- | --- | --- |
| Control | `control/initialize`, `control/shutdown`, `control/cancel` | Negotiate a connection or close it. Cancel validates a string `request_id` and currently returns `cancel_requested: false`, without cancelling work. Shutdown takes no params; cancel accepts only `request_id`, not an idempotency key. Initialize follows intent-specific rules. |
| Session | `session/list`, `session/get`, `session/rename`, `session/kill` | Inspect, rename, or terminate sessions. List/get are RO. |
| Client | `client/list`, `client/detach`, `client/set_layout_owner` | Inspect clients, detach a client, or atomically select an attached interactive primary as layout owner. |
| Window | `window/list`, `window/create`, `window/rename`, `window/select`, `window/close`, `window/layout`, `window/rebalance` | Inspect, create, name, select, close, or arrange windows. List is RO; rename is naturally idempotent when unchanged. Layout and rebalance are primary-only presentation mutations. |
| Pane | `pane/list`, `pane/create`, `pane/select`, `pane/resize`, `pane/move`, `pane/swap`, `pane/break`, `pane/join`, `pane/close`, `pane/rename`, `pane/zoom`, `pane/input-sync`, `pane/attention`, `pane/status`, `pane/notice`, `pane/capture` | Inspect panes, mutate layout and presentation, control synchronized input, completion attention, source-owned status, or bounded notices, or capture pane content. List is RO; capture is RO when policy permits. Status and notices are available to primary and automation clients; rename, zoom, and input synchronization are primary-only. |
| Buffer | `buffer/list`, `buffer/create`, `buffer/read`, `buffer/delete` | Primary-only bounded internal paste-buffer inspection and mutation. List/read are RO; create requires explicit replacement for existing names. |
| Frame | `frame/read` | Read rendered frame fields and text (RO). |
| Terminal | `terminal/view`, `terminal/presentation/acknowledge`, `terminal/step`, `terminal/resize`, `terminal/command` | Render a client view, acknowledge receipt-bearing local frame commits, submit bytes/primary size, update exact-client observer geometry, or invoke a terminal command. Presentation acknowledgement is available to primary and observer clients; primary-only mutation applies to step and command; resize is observer-only and never changes primary or canonical geometry. Negotiated observer v3–v5 uses the resulting pushed render instead of fetching another view. |
| Agent | `agent/list`, `agent/task/list`, `agent/spawn`, `agent/shell/show`, `agent/shell/hide`, `agent/shell/command` | Inspect agents/tasks (RO), manage an agent shell, start prompt work, or spawn an agent. |
| External agent | `agent/external/launch`, `agent/external/register`, `agent/external/renew`, `agent/external/deregister`, `agent/external/presentation`, `agent/external/usage` | Additive `external-agent/1` launch capability, observational identity/presentation lease and durable usage reports. Launch issuance requires an attached primary; hook requests require capability-only authenticated Unix ingress, not an initialized client role. |
| Approval | `approval/list`, `approval/decide` | Inspect pending approvals (RO) or make a primary decision. |
| Configuration | `config/get`, `config/set`, `config/unset`, `config/reload`, `config/validate` | Inspect or validate config (RO), or mutate/reload it. |
| Project trust | `project/trust/list`, `project/trust/inspect`, `project/trust/decide`, `project/trust/revoke` | Inspect or decide project trust. |
| Remote trust | `remote/status`, `remote/invite`, `remote/client/list`, `remote/client/rename`, `remote/client/revoke` | Inspect or mutate paired-device trust. These methods require an initialized primary over authenticated local Unix control; even a paired Iroh primary is rejected. Invite, rename, and revoke require idempotency keys. |
| Snapshots | `snapshot/list`, `snapshot/create`, `snapshot/resume`, `snapshot/delete` | Inspect snapshots (RO) or persist, load, or delete layouts. |
| MCP | `mcp/list`, `mcp/retry` | Inspect configured server/tool availability (RO) or retry a server. |
| Events | `event/list` | Replay retained, authorized events after `after_event_id`; RO. |

When an explicit human Resume supersedes an unissued proposal, its pending
approval no longer draws attention or appears in `approval/list` with
`state: "pending"`. Use `state: "cancelled"` to inspect the retired request
in the live session. A cancelled request has no decision or deciding client,
and `approval/decide` cannot grant it. Decision-only snapshots do not include
cancelled requests.

### Queued agent prompts

When the runtime queues an ordinary idle-pane prompt for preparation,
`agent/shell/command` returns `kind: "mutated"`, `command: "prompt"`,
`body: null`, and `turn: null`. This acknowledges the submission, not a
started turn or provider execution. Project configuration and history preparation
can still be pending. Trust and prompt-submit hooks must permit admission before
provider work begins. A turn becomes visible in `agent/task/list` after admission;
preparation failures are reported in the source shell. An
idempotency-key replay returns the original reply even after preparation
finishes. A prompt admitted inline may still return `kind: "turn_started"`.

For deferred prompts, bounded workers check project policy before submit hooks
and again after history preparation. Each check commits a decision for the
original submission; cancellation or a change to its live owner can still
prevent effects that have not started. External file edits after a worker's
last read may not be detected by that check. Neither a worker decision nor the
submission reply means the provider has started.
Each issued preparation check expires after 30 minutes, independently of the
subsequent turn timeout. A late result cannot start a turn or replay hooks.

The asynchronous host writes shared readline recall for framed prompts and
slash commands through its ordered persistence worker. A command reply does
not mean that its recall entry has reached disk.

## Terminal frontend contract

### Restricted external harness registration

An attached primary calls `agent/external/launch` with `pane_id`, lowercase
`harness`, and `version`. The response returns a random `launch_token`, monotonic
`generation`, a 120-second launch deadline and a 60-second renewal lease. The
launcher must deliver the token privately; do not put it in argv, logs or config.
Launch issuance deliberately bypasses the generic request replay cache. A lost
issuance reply requires a new capability; the unused binding expires.

Optional positive `root_generation` narrows this attached-primary issuance to
the retained predecessor's same UID, harness, pane and kernel root incarnation.
It is numeric provenance, not a credential or authorization to initialize a
primary. Missing/expired witnesses and replaced roots reject before allocation;
no unfenced fallback is allowed. A retired registration's finite tombstone may
supply provenance, but its old capability remains retired. This is an explicit
primary API constraint, not a vendor-launch wrapper or ordinary enrollment path;
vendor callbacks must not receive general primary authority.
Internal ordinary-enrollment groundwork now supports native connection-origin
UID/PID lookup on Linux and macOS with exact socket-option result bounds and
positive PID checks. Those primitives alone are not admission authority:
ordinary control still uses its established user/role gates. An inherited/passed
endpoint retains origin evidence rather than attesting its current writer.
Native ancestry groundwork pairs parent and creation token in one bounded
Linux procfs or macOS libproc record. The worker-oriented resolver retains at
most 128 links, checks a cooperative 100ms budget and reobserves every link;
missing, changed, unrelated, cyclic and over-budget evidence fails closed.
It does not read argv/environment or invoke helpers. Two passes are not an
atomic tree snapshot, executable attestation, current-writer proof or vendor
client/session association. The persistent-producer admission slice below
adds separate root/producer/sender fences; the primitives alone grant no new
authority. Only Linux execution is qualified; macOS runtime behavior requires
its own validation.

Socket origin PIDs can remain visible after their process exits, so a fresh
PID/start lookup alone cannot exclude reuse before the first observation.
Linux-only lifetime groundwork uses `SO_PEERPIDFD`, not `pidfd_open(pid)`, and
checks the exact socket-origin process is alive around each native record read.
Its retained descriptor is private and close-on-exec. Dead origins and changed
records reject; older kernels without the option and other platforms fail
closed. macOS requires a reviewed native lifetime/version equivalent before
this boundary can support admission there. Ordinary UID-only control is
unchanged, and lifetime evidence still does not attest a current writer.

Ordinary Unix runtime connection adapters now retain optional lifetime anchors
before frame handling. Capture runs off the runtime actor with an owned socket
duplicate, so cancellation cannot recycle the worker's descriptor. Connection
clones share the same anchor; unbound/remote/wrong-user/initialized connections
cannot attach fresh evidence, and recapture cannot replace an existing anchor.
Unsupported capture leaves ordinary UID-only control usable with no origin
evidence. Hosted sessions publish their own control socket through these shared
runtime adapters; the host administration front door is not a telemetry route.
Retaining an anchor alone grants no role or vendor registration.

Linux direct-parent lifetime groundwork derives the parent from a live socket
origin's native PID/parent/start record, never a supplied PID. It checks parent
birth and same-user evidence before/after pidfd capture and rechecks the helper's
exact birth/relationship. The retained private CLOEXEC parent fd remains distinct
from the helper socket-origin anchor, with zero-timeout death polling and a
cooperative100ms budget. Helper exit does not imply parent exit; socket EOF does
not prove either. Dead/reused/reparented/unreadable/cross-user/init/self or late
evidence rejects. Other platforms remain unsupported without numeric fallback.
This captures provenance only: there is no hook admission consumer, vendor
attestation, actual client/session association or pane authority. Consumers must
reject a surviving pane shell as producer and require separate writer/ancestry/
actor commit fences; two observations do not form an atomic process-tree snapshot.

The retained parent can additionally capture its own root chain off actor after
helper exit. This reuses the socket-backed bracketed walker and aggregate budget,
but includes a CLOEXEC duplicate of the exact original source lifetime (never a
fresh numeric source open). Source plus ancestors are charged before duplication/
capture; failed work and last witness drop release their ownership. Polling fails
if the verified source dies even with a surviving pane root, or if an intermediate
ancestor dies while source/root survive. The original parent descriptor may be
dropped independently without replacing the witness. Source-as-root, unrelated
or stale roots and exhausted capacity reject. Capturing this chain still grants
no producer registration or observer/client/usage rights: actual source, session,
observer freshness and policy/actor consumers are unfinished work, not implicitly
derived from ancestry. Unsupported platforms stay fail-closed.

#### Declared curated-command creator admission (implemented slice)

`agent/external/curated-enroll` accepts only either exact fixed declaration:
`harness: "claude"`, `observer_kind: "curated-command"`,
`source_contract: "claude-curated-command/1"`; or `harness: "codex"`,
`observer_kind: "command-hook"`, `source_contract: "codex-local-command/1"`.
Crossed declaration fields reject. Each uses `session_boundary` one of
`startup`, `resume`, `clear`, or `fork`, plus bounded `pane_id`, `version`,
`external_session_id`, `display_name`, and `observer_instance`. Unknown extra
fields, generic helper/server kinds, other profiles and compact-only initial
boundaries reject. These labels are self-reported selectors/declarations—not
vendor executable attestation, proof a mod is approved/loaded, or session billing.
Native namespace lookup includes harness, so identical creator/root/session and
display metadata across declarations cannot alias registration/accounting. The
accepted boundary is part of the current observer's exact retry identity. Changing
it on the same instance conflicts instead of reporting an unchanged registration;
a fresh instance still needs the exact predecessor generation. Successful rotation
updates the accepted boundary with its namespace selector; failed handoff changes
neither. This fence does not certify vendor same-ID clear/resume/fork or restart.
The installed Claude revision3 entry has one narrower paired-clear path: one
completed main clear end and its next observed same-ID clear start in that loaded
module use the locally captured public predecessor with a fresh instance/lifetime.
Native rotation still requires the exact live creator/root and predecessor. Old
timers and delayed end completions cannot acquire the successor. Intervening or
overlapping starts, failed/lost/invalid replies and missing predecessor remain
unavailable without new-admission fallback. Restart/reload, resume/fork and
historical expense attachment are not implied by this lifecycle subset.
The Codex local profile describes exec of the fixed helper into the actual creator's
direct child, not a retained intermediary shell or shared-server association.
The fixed installed `codex-hook` helper now sends this exact declaration for
normalized main SessionStart startup/resume/clear/fork over one bounded Unix
exchange using standard route hints. It emits only neutral JSON, discards daemon
results/errors and supplies no fd3, credentials or general role.
Codex's restricted `agent/external/codex-observe` also accepts fixed
`PreToolUse`, `PermissionRequest`, and `PostToolUse` events with the existing exact
`turn_id`. These events require an already admitted current turn and original
native creator/root/epoch. Permission wait is presentation only; tool events are
running activity, not prompt submission, approval or usage evidence. Replays are
sequence-inert and interruption dominates later activity. No extra public fields
or capabilities are granted.
`agent/external/codex-observe` accepts `pane_id`, `external_session_id`, fixed
`event`, and bounded inert `turn_id`. PostModelRequest additionally requires
normalized `counters` (or null for unavailable). SubagentStart/SubagentStop and
child model callbacks carry explicit `agent_id`; other lifecycle events cannot
use child selectors. SessionEnd accepts pane/session/event only, without turn or
child fields. The indexed candidate must retain the original fixed instance at
epoch1. Kernel parent PID narrows candidates only; native worker and actor still
prove exact helper writer, retained creator/root/generation and ancestry.
Rotation and retirement reject rather than adopt the newest source. Known app-server
invocations, including stdio whose persisted remote control can activate, are
refused with
`unavailable-codex-native-client-session-association`; unknown native topology
fails closed. Inherited launcher MEZ, ancestry or cwd cannot prove a shared
server's requesting client. No invocation bytes enter diagnostics or transport.

`agent/external/pairing-probe` accepts `launch_token` or an explicit
`no_original: true` over uninitialized same-UID Unix ingress with confirmed
writer evidence. It returns bounded protocol/server-instance, config-root and
original-association identity used by the fixed helper for sticky selection;
wrong-UID, wrong-root, invalid/expired receipt and initialized connections are
rejected. `agent/external/codex-paired` is the equivalent restricted uninitialized
method for a verified app-server-child helper: it accepts `launch_token`,
`pairing_generation`, `server_instance`, `external_session_id`, fixed `event`
(SessionStart/UserPromptSubmit/Stop/PermissionRequest/PreToolUse/PostToolUse/
Interrupt/SessionEnd/SubagentStart/SubagentStop/PreModelRequest/PostModelRequest),
optional bounded `turn_id`/`agent_id`/`session_boundary`/`counters`, and for the
paired relink worker only `worker`, `daemon_pid` and `daemon_start_token`.
SessionStart requires an unchanged valid boundary; PostModelRequest counters omit
unavailable usage explicitly. The server re-proves same-UID writer credentials,
receipt ownership/root, current server instance and app-server daemon topology
before admitting a detached server-scoped observational identity. No pane row is
required after handoff. Responses contain only bounded identity/status, durable
ledger ACK fields for model requests, or explicit unavailable reasons/coverage
gaps; no vendor content, credentials or paths are returned. Paired source state
is daemon/receipt-keyed so a successor server verifies the same request/outcome
markers in the shared config-root accounting ledger and never duplicates expense
or lifecycle effects. Wrong UID, config root, protocol, forged/malformed receipt
and stale or reused process identities fail closed. Worker delivery is accepted
only after verifying the claimed live daemon incarnation/topology; it grants no
additional authority. `agent/external/codex-observe` remains the direct curated
path and continues to refuse known shared app-server topologies.

Daemon presentation sequences advance only for changed main lifecycle facts.
Per-source ingress tickets remain held through actor settlement; native workers
wait within existing deadlines without blocking the actor. Model plans must be
serving before worker I/O, so another callback cannot replace captured custody.
Cancellation releases finite ordering holes and replies preserve original IDs.
The 4096-turn main fence retains old IDs and rejects exhaustion. Stop means ready,
not success; Interrupt dominates later activity on that turn. Exact SessionEnd
retires only the captured source, never kills the creator or clears expense.

Original first-epoch source custody can remain dormant after idle expiry while
its retained native creator/root live. Rows are hidden and presence goes offline;
survival alone renews neither observer proof nor lease. Only a changed genuine
main lifecycle fact can recover the same original identity and finite lease.
Replays, model counts and child events do not wake the parent. Original admitted
outcomes can settle while dormant. Explicit end, root loss and observer replacement
remain closed fences, and missing presence cannot allocate a replacement identity.
This is finite observational proof, not continuous idle health.

The installed synchronous PreModelRequest/PostModelRequest source supplies
per-request usage. A genuine native Pre captures one immutable durable origin
from its actual hook working directory and trusted project inventory, independently
of creator/pane cwd or payload paths. Overlapping Pre writers quarantine their
turn rather than pair by nearest/newest callback. Post keeps the original origin,
including after cwd changes, view reset and transport retry. Failed/cancelled
requests preserve incurred counts; absent categories stay unknown and inclusive
cache/reasoning subsets are validated. Selected model and context/cumulative
occupancy totals never become response dimensions or extra expense. Response
provider/model remain unavailable when absent from this source.

Main and child requests share sixteen active/retained custody slots, with finite
settled replay hints. Both model hooks use explicit async=false/timeout=3; the
helper performs at most two immutable bounded telemetry attempts. Only a typed
positive-revision durable ledger ACK completes Post delivery. Refusal/lost ACK
keeps the original normalized report for bounded later delivery, never triggers
provider replay, and exposes fixed readiness/counter/delivery/capacity gaps.
No alternate ledger or usage RPC is introduced.

Revision7 adds neutral SubagentStart/SubagentStop hooks while retaining exact
revision6 upgrade ownership. A genuine native Start binds at most128 child
identities under the exact original parent session, with4096 aggregate child-turn
fences and no eviction. Child/sibling turn keys are disjoint from valid main turn
selectors. Child requests retain their own native hook cwd and original custody
under the shared durable owner. Child facts cannot repaint, renew or retire the
parent. SubagentStop may continue, so it proves neither death nor request completion;
a later genuine Pre can admit continuation. Old retired child turns cannot reopen,
and parent/source/root/epoch fences end the association. Child SessionStart/End
cannot allocate or retire a main source; unknown children cannot import history.

Lifecycle hooks, separate OTEL completion-like fields and TUI last/context totals
are not request readiness or additional usage deltas. Bootstrap preserves authored
exporters, settings and vendor hook review/disabled policy. No collector/exporter
rewrite is needed for this model-hook path. Installation remains separate from
actual vendor loading, runtime delivery and unsupported client association.
The original fixed command-hook instance coalesces only its exact boundary. A
same-ID resume/clear/fork boundary is not an identical retry and requires a fresh
observer with captured predecessor evidence; the neutral helper retains none.
Retired source namespaces remain fenced. This is a deliberate fail-closed gap,
not qualification of actual transitions or cross-process restart/replay continuity.
The documented curated argv API identifies its direct creator contract; only
the helper's real same-user Unix origin/current writer, native captured parent
and exact creator/source/root lifetimes authorize that physical association.
The creator cannot be the pane root or an unrelated process. Native ancestry
does not certify client/session mapping for a related shared/preexisting server;
adapters must not use this declared local creator profile as that mapping. No
payload PID/name/cwd/focus/routing environment supplies authority.

The shared bounded native worker runs off actor and actor settlement consumes
its reservation and rechecks exact helper/creator/root/deadline before existing
observational registration. Limits remain 32 pending, frame8192/metadata4096,
2s total admission and the shared 512-descriptor/100ms capture budget. Credentials
stay service-owned: the reply includes registered/agent/run/epoch/public
generation/observer-witness/session/expiry metadata, empty controls, no
`launch_token`, `usage: "unavailable-source-continuity"` and
`observer_transport: "unavailable-curated-freshness"`. Exact creator/session/
instance retry keeps original source/accounting identity and does not itself renew
expiry; daemon maintenance can independently extend a healthy lease. Different
instances fail closed unless they supply the exact current positive JS-safe
`predecessor_generation` for an active same-native-creator/session binding.
Explicit rotation revalidates original creator/root/current helper evidence,
preserves agent/run/accounting/native-anchor identity and replaces the public
generation/witness/observer epoch using the shared actor-owned rotation path.
It clears presentation and proof sequence/time; the new observer starts unobserved
and gains no socket, client or usage rights. An identical transition retry must
include its original predecessor, and does not itself refresh proof or expiry.
Stale/concurrent predecessors, retired instances, public JS-safe overflow and
exhaustion of the 128-instance run fence reject without changing the current
owner. The original bounded namespace anchor changes only its binding selector;
retirement cannot be undone by a replacement request. The fixed `harness-source`
capsule can project an explicit positive JS-safe predecessor, rejecting null or
ambiguous input, and accepts only a newer-generation/epoch-above1 public receipt.
The separately rendered SDK successor body freezes an actual captured prior
session/run/agent/generation/witness/epoch, supplies only that predecessor and
requires a matching stable run/agent, fresh generation/witness and epoch+1 reply.
Missing/mismatched prior evidence is unavailable, never initial-admission fallback;
new timer closures pin only their successor selectors with their own sequence.
Automatic module handoff/persistence/teardown, new/resume/fork policy and installed
scheduling remain unfinished; these primitives do not discover a newest observer.
After expiry, both same-instance retry and changed-instance replacement fail
closed for that native creator/root/session even if the private capability
tombstone is GC'd or snapshot cleanup clears its binding. A separate runtime-only
non-authorizing fence shares the original creator lifetime and retains only the
original source/root/session/binding selector. It is capped at 256 namespaces,
rejects exhaustion without evicting live entries, and maintenance releases it
only after actual native creator death (or whole runtime destruction). This is
not durable usage identity/restart replay, and no capability is persisted or
observer freshness inferred from retained ownership.
Separately, telemetry schema5 stores up to65,536 domain-separated native source
digests and server-issued accounting owners. Off-actor lookup qualifies native
boot-session UUID, UID, root/producer incarnations, evidence kind, harness and
main-session selector; actor lifetime/deadline fences remain authoritative.
Registry recreation can reuse the exact live source namespace. Native IDs, paths,
callbacks and credentials are not stored. Unavailable boot/store/capacity keeps
lifecycle observational and usage unavailable; mappings are never silently
evicted. Ordered-report, baseline and cross-process resume/fork continuity are
still unfinished, so this checkpoint does not enable ordinary usage reporting.
The curated native component suite additionally reconstructs ephemeral registry
and ledger-handle state while retaining the same live root/creator. It qualifies
the same durable owner and original request time, changed observer witness despite
numeric generation reuse, rejection of old heartbeat/begin/end selectors, inert
committed-report replay and one distinct report charged once. This is not an
actual daemon restart, snapshot/root replacement or cross-process continuation.
A separate real-native curated fixture calls the actual snapshot-message restore
owner. Restored external metadata cannot revive discovery, status, queued proof,
or heartbeat/readiness/report selectors for that living namespace, and prior
durable expense remains intact. It does not restart the daemon or pane processes.
The pane-root replacement fixture separately terminates and starts actual roots,
then normally invokes another creator/helper. Kernel root/creator incarnations,
observer witness and durable owner change; old queued/public proof is refused,
old expense survives and one distinct new request commits once under the new
owner. This does not borrow the old namespace or qualify historical report import,
full daemon restoration, vendor resume/fork, or cross-process replay continuity.
Telemetry schema 6 separately stores canonical opaque observation digests across
model/category/project groups. Internal observations get server-derived stream
identity and publication order; caller epoch/sequence changes cannot recharge an
ID. Changed immutable payloads conflict, and all accounting evidence commits
together. Tombstones survive 91-day raw-event/receipt pruning, with explicit
65,536/source and 1,048,576/global capacity refusal instead of silent eviction.
Legacy reporting semantics remain unchanged. Ordinary observation-mode RPC,
attachment baseline and legacy layout handoff are not enabled by storage alone.
An internal same-owner OpenCode handoff can adopt an exact existing compiled
legacy delta receipt into source-wide observation replay without adding expense.
It retains old checkpoints/receipts and exact completion-millisecond conflicts;
generic conversion, changed payloads and missing/foreign evidence reject. The
alias commits atomically under the existing ledger writer transaction. This is
not a new RPC, cross-owner recovery, historical-import permission or completed
runtime/producer bounded-stream migration.
The pure OpenCode normalizer exposes an immutable observation/legacy candidate
pair: original message digest, inclusive counters, grouped model/category epoch
and exact legacy completion time. This is internal migration data, not source
authority or standalone reporting; native worker/producer wiring is separate.
The internal admitted-worker bridge accepts only a pair matching the entire
frozen legacy report. It retains the original reservation/provenance, rechecks
before execution and requires actual worker-published completion at settlement.
Rejected attachment leaves work available to settle/release; it grants no new
RPC, source authority or request marker and does not consolidate old projections.
An internal read-transaction group snapshot derives same-owner membership from
durable aliases and validates canonical checkpoint identities. Shared checkpoints
count once; model/project/category coverage stays separate. Membership and field
reads are bounded, totals/revisions use checked arithmetic, and absent evidence
is unavailable rather than zero. Unaliased legacy history remains excluded. This
reader writes no expense/alias evidence and grants no admission or delivery ACK;
actor cache consolidation and reset-baseline preservation remain separate work.
For admitted exact handoffs, the worker captures the group under the same
immediate writer transaction as alias adoption and checks its exact checkpoint
member before commit. Validation failure rolls adoption back. A single immutable
worker publication carries commit and group after success; a second post-commit
read is not coherent evidence. Frozen report checks fence reservation/execution/
settlement, and rejection releases the original stream key. No new RPC, source
recovery, actor-cache consolidation or reset-baseline migration is implied.
Separately, internal exact-pair admission reserves the canonical group before
capacity enforcement, reusing unchanged legacy authorization. A same-scope
existing legacy member may supply one replacement slot; unrelated reservations
remain conservatively counted. The actor reconciles only actual published group
evidence, validates original scope, preserves member high-water versions and
the sum of original reset baselines, then replaces cache entries atomically.
Bounded routing keeps delayed member replies in their group; stale snapshots
and replay cannot restore reset expense. This is not ordinary producer ingress,
native source association, historical import or cross-owner continuity.
Usage admission explicitly rejects internal `observation` mode before reserving
legacy accounting work; field-name schema validation is not a mode enum or an
authorization substitute. Ordinary bindings remain rejected on that legacy path.

Telemetry schema13 adds a semantic version fence for legacy-launch OpenCode
aliases; migration from12 changes only the version in the existing transaction.
Expense, native source identities, receipts, request metadata and reset facts
remain unchanged. Older binaries refuse the newer format rather than interpreting
shared-stream reports as fresh per-message expense.

Telemetry schema14 adds an internal canonical Copilot-call alias table. Schema migration alone grants no
wire admission; the separately qualified adapter methods below consume it. The storage prerequisite
commits alias and expense through the same writer, preserves unknown original
request origin and first observation time, and acknowledges compatible duplicate
reporters without exposing another owner's pane checkpoint. Optional counters
remain unknown; zero known totals can receive a durable receipt without an
expense row. Conflicting metadata and missing retained original observation/alias evidence
fail closed. Ordinary raw receipt/event pruning retains canonical replay ACKs.
Old generic observations are preserved, not silently adopted. Current revision7
supplies the separately fenced native terminal ingress, bounded live SDK
projection and exact missing-default activation described below. The schema alone
still grants none of that authority; original pre-request provenance and actual
vendor loading remain unqualified.


Normal capability-only `agent/external/usage` admission now recognizes the known
OpenCode completed-message delta layout after UID/current capability/registration/
session authorization and server-owned owner/origin assignment. It uses the
canonical64-hex message epoch and exact completion milliseconds, not a caller
migration flag or observation mode. Exact old receipts adopt without expense;
fresh messages atomically write one shared model/category/project checkpoint,
immutable alias and actual expense. Old missing receipts and changed finalized
metadata conflict. Alias limits and replay-at-capacity rules remain unchanged.
The legacy worker's coherent snapshot keeps all ownership/digest/group checks,
reserves the canonical projection before capacity enforcement, and preserves
reset/member high-water facts at actor adoption.

This explicit legacy scope may lack a native mapping; it never allocates one or
grants native request/cold recovery rights. Conflicting mappings reject, and
strict native storage/snapshot APIs continue to require native mapping. Generic
legacy layouts retain their semantics. Ordinary native OpenCode finalized-message
reports use the separate source-wide `agent/external/opencode-observation` path
below; legacy adoption neither supplies that producer nor attaches history to a
new owner.

### Ordinary OpenCode completed-message observations

`agent/external/opencode-observation` is restricted to capability-only Unix
ingress for an ordinary OpenCode enrollment with a live native producer and a
durable mapped source owner. It accepts only the private token/generation,
exact registered `external_session_id`, positive `sequence`, and one strictly
typed completed assistant `message` containing stable message ID, provider/model,
completion milliseconds and evidenced input/output/reasoning/cache counters.
Unknown fields, content, paths, costs, foreign sessions, non-assistant/user
snapshots, missing counters and non-durable sources reject before reservation.
The daemon reuses the checked OpenCode inclusive normalizer and source-wide
observation epoch, freezes the original enrollment owner/project attribution,
and commits through the shared off-actor accounting worker. Exact report replay
acknowledges durably without new expense; changed finalized payload/identity or
same-identity attribution conflicts. Duplicate fields and request frames share
the 4096-byte observation metadata limit within the bounded 8192-byte ingress envelope; no request marker or legacy per-message
checkpoint is created. A committed report exposes `completed-message-external-reported`
coverage. The shared client retains at most 16 pending normalized reports in
process memory, retries one frozen report at most twice per call, flushes
retained reports after reconnect, and treats capacity/outage/conflict as explicit
unavailable rather than zero or provider replay.

### Native request-bound accounting

`agent/external/usage-begin` accepts only `launch_token`, `generation`,
`external_session_id` and a canonical lowercase64-hex `request_id`. An existing
persistent native producer with a mapped namespace must use its own original
qualified socket. Database/object qualification is off actor with32 pending
admissions,2s cooperative admission and one8192-byte body per frame. Captured
trust/inventory snapshots are bounded at4096 records; missing or unqualified
native cwd/mapping remains explicitly unattributed. Payload projects/PIDs/owners,
legacy/initialized clients, foreign sources and stale roots cannot allocate
readiness. The worker seals its actual durable origin result; a supplied success
alone cannot acknowledge it. Reply is `external-request/1`, `accepted:true`, the
original request ID/time, non-authoritative opaque `source_witness`,
`origin:project|unattributed`, and empty controls. The source witness is derived
from the server-owned accounting namespace, not a request timestamp or client
claim. A changed witness rejects restored readiness even if timestamps coincide.

`agent/external/usage-end` accepts that private source identity plus `request_id`,
opaque64-hex `event_id`, `observed_at`, `provider`, `model` and checked `counters`.
It has no epoch, sequence, project, baseline or arbitrary RPC selector. The
original ready marker supplies attribution and the server derives the stream and
publication order before reserving accounting work. Native completion replies
must match worker-published durable facts. Marker completion and all ledger
evidence commit together; changed/detached/foreign markers cannot rebill a request.
Readiness cache holds at most 4,096 reconstructible metadata entries, with
metadata-only eviction and retired-source cleanup; durable request/deduplication
evidence is not evicted. After completion/restart/cache miss or lost reply, retry the same
original begin to restore its immutable metadata, then resend the same report.
This is telemetry-only recovery, never provider/request replay or newest lookup.
The original ordinary socket request-end worker also has a finite precommit
contention retry: initial invocation plus at most two more,100ms then500ms spacing
after failure, within one2000ms monotonic dispatch horizon. Only exact base
SQLite BUSY/LOCKED at exhausted idempotent WAL setup or expense BEGIN IMMEDIATE
qualifies. Schema/statement/COMMIT failures, extended-code variants and worker
uncertainty do not. All attempts retain one original admission/reservation/reply,
native source, request origin and normalized report; no new begin is minted.
Queue delay cannot extend the horizon; a blocking operation can finish later.
Closed reply receivers do not undo expense, and late completion cannot restore
retired presentation or consume a replacement control owner's reservation.
Legacy and curated helper usage remain one-shot. This is retained-task memory
recovery, not a durable inbox or task/service/process/daemon restart guarantee.
Producer-initiated resend/reconnect remains conditional on retaining the original
normalized outcome/readiness and freshly qualifying the same native accounting
source. Current
client pending outcomes are process-local, not a durable outbox. A changed
root/creator/session gets a distinct namespace, not permission to import its
predecessor's completed history. No-gap delivery across actual process/daemon
restart or cross-process resume/fork remains unqualified until a vendor-backed
continuation witness and persistent outcome recovery or supported cumulative
source are implemented; unavailable history is a gap, never a new charge.

The installed shared-client acceptance fixtures exercise two separate supported
cases through real native Unix admission and temporary SQLite storage:

- Same-client socket reconnect after the server commits a report but its whole
  first durable ACK is withheld. The original ticket/report survives; the retry
  returns `durable: true, applied: false`. The source, stream, request,
  observation and expense-event counts stay one, with the original input total.
- Same-live observer replacement. A fresh successor-local ticket recovers the
  original marker/time/source witness/origin; replay does not recharge expense.
  Old client tickets do not transfer, and changed finalized counters are denied.

These are shared-client synthetic-producer checks, not six vendor SDK/loader
certifications. A successful reconnect does not authorize a different native
source, restore a missing control-service anchor, or turn a pending outcome into
an acknowledged commit. Repeated loss or exhausted client retry remains visibly
unavailable; there is no guaranteed no-gap delivery during permanent outage.

Telemetry schema12 retains the source-activation ledger introduced in8 and extended through11.
Migration preserves existing namespace, request origin and expense rows and does
not manufacture accepted facts for legacy mappings. Worker-side primitives can
record one exact prepared/accepted/retired attempt per mapped source, reconcile
exact committed retries and retain absorbing retirement tombstones. Attempt and
ancestry digests are fixed-size; a captured same-boot window is at most 60,000ms.
There is a 65,536-record cap with explicit refusal, not eviction. Decoding and
revision arithmetic are checked; malformed/future state and migration collisions
fail closed. The ledger contains no native IDs/paths, launch credentials or
callback/transcript content, and its transitions do not charge expense.

Schema11 stores one fixed32-byte history-gap intent before a NEW warm observer
can be admitted on a retained known source. If that write fails, the new
transition refuses while old current authority survives. Optional later observer
publication includes the complete admitted ID set and atomically clears only
its own gap; later intents fence older repairs. This closes the case where B's
publication fails and C would otherwise persist only A/C, forgetting retired B.
Cold recovery refuses unresolved history. Pre11 migration preserves original
records/expense but marks completeness unknown, not retroactively proven. Reads
do not create/migrate a store. No public nonce supplies native authority.

Schema9 keeps the original activation proposal unchanged and adds a separate
optional latest renewal checkpoint(start/expiry boot milliseconds) in the same
bounded row. The window remains at most60 seconds. Migration adds NULL values,
preserving original receipts, request origins and expense; migration failure
rolls back columns and version together. A worker-only CAS can extend only an
already-live Accepted record at its exact revision. Start cannot move backward,
expiry must advance, and an exact committed retry performs no second update.
Prepared/expired/retired/stale/conflicting or exhausted facts refuse; final
retirement preserves the checkpoint. Paired fields, numeric types, bounds and
stage/revision grammar are checked on read, including with damaged SQL checks.
This does not add an RPC or enable cold recovery. An internal worker requalifies
an originally admitted ordinary
source's native writer, live observer, exact retained ancestry and boot clocks,
sharing one physical permit/cached outcome and the acceptance/retirement I/O
fence. It performs one immutable CAS at most; repeated execution cannot retry a
failed write. Its two-second deadline is cooperative, not syscall preemption;
late metadata commitment is not public success or fresh admission authority.
Connected ordinary observers now schedule optional lifetime metadata from existing
idle maintenance, at most once per 30-second monotonic scheduling interval. The
existing 32-slot native/publication admission bound, original physical permit and
repository are retained. The persistence lane returns an opaque actual-join
receipt; final actor checks bind registry incarnation, binding/run/observer epoch,
slot, store, root, observer, deadline and retirement. Injected/duplicate/stale
completions cannot manufacture success or consume another incarnation's IDs.
Unavailable metadata does not retire a healthy observer or recharge expense;
another paced qualified intent is not replay of the failed attempt. Persisted
public observer takeover and typed cold recovery remain unavailable.

Schema10 additionally stores bounded public replay-fence metadata on that same
row. Schema9 migration leaves it NULL/unknown; it cannot invent an observer from
an existing accounting namespace. The actual actor-sealed acceptance worker
initializes only digests of the public instance and operation, generation1 and
one seen instance. Its closed version1 binary form is107..4171 bytes with at most
128 sorted unique instance digests, checked again on reads even if SQL checks are
damaged. An exact-fence CAS advances the independent public generation
without changing native lifetime revision/window/checkpoint or charging expense.
Exact intent replay is inert; old IDs, stale predecessors, unknown legacy state,
expiry/retirement and capacity/generation exhaustion refuse without eviction.
Raw identifiers/credentials are not stored. This initial capture/storage work is
NOT runtime observer handoff or cold-service admission; those still require fresh
native and final actor/publication integration. Current retirement workers now
retain their original public fence before I/O. The SQLite mutation, committed
retry, bounded recovery and tombstone reply all require that SAME fence as well
as the original source/revision; NULL is exact unknown/Prepared, not a wildcard.
An old worker cannot learn a stored successor's fence or acknowledge its equal-
revision tombstone.

Actual same-live observer rotation/resume now queues native observer metadata on
the existing bounded renewal/persistence lane, sharing the original source's
one physical worker permit and I/O lock. It independently verifies original-kind
writer/ancestry/boot-clock evidence and preserves lifetime window/revision,
namespace, checkpoint and expense. The anchor retains one immutable operation
scope (predecessor plus its own committed receipt, no parent chain). Its exact
commit is recorded under the source lock before postchecks/unlock, so end before
mutation closes the predecessor and end after mutation closes its own successor,
including before final actor acknowledgment. Failed intents remain cached; no
blind write replay or new physical budget is allowed. Final metadata health still
requires observed worker join and current actor/native ownership checks. This
same-live integration does not enable recovery after full control replacement.

Successful initial native acceptance can add a closed historical `source_receipt`
to the enrollment result:

```json
{"protocol":"external-source-activation/1","activation_id":"<64 lower-case hexadecimal characters>","observer_generation":"1"}
```

The activation ID selects only the original random attempt; it contains no native
identity, path, accounting owner or credential. Observer generation is decimal
**text**, not a potentially truncated JavaScript number. Only the original
actor-qualified worker's successful acceptance cache supplies it after final
publication checks. Prepared, unexecuted or failed acceptance has no such field;
caller-provided success cannot fabricate it. This is initial historical evidence,
not a current-observer checkpoint, liveness/expiry guarantee, namespace permission
or recovery acknowledgment. Authenticated `agent/external/renew` can additionally
return this closed field from the current observer's actual cached acceptance or
committed operation. A pending warm successor cannot export the predecessor as
its own checkpoint. This performs no actor database read and promises historical
evidence, not fresh durable eligibility; cold independently checks the live store.

The shared persistent client retains validated public checkpoints in memory and
copies only those public selectors to a successor, not private credentials or
accounting tickets. Known-source warm transitions refresh through at most three
serialized authenticated renewals (0/100/250ms pacing, one2-second horizon). Only
an answered same-live RPC refusal can select one explicit cold intent. Transport
loss retains the exact previous intent instead. The cold operation/checkpoint is
frozen across reply loss and never becomes bare initial/newest-owner lookup.
Typed cold success requires the same activation, exact successor DECIMAL TEXT
generation, initial observer epoch and changed private handle/witness. Exact
accepted retries do not reset lifecycle ordinals twice. Original request/report
identity, witness, origin, admission time and normalized counters remain unchanged;
no provider work or historical charge is replayed. A never-received checkpoint,
unresolved history gap or expired/retired/changed source remains unavailable.
Pi17/OpenCode15 introduced this client; Pi20/OpenCode16 retain the same shared
transport while adding ordinary OpenCode completed-message delivery. The
preceding Pi19/OpenCode15 and older Pi15/OpenCode13 bundles remain recognized as
independently frozen installer history.

A daemon replacement that starts a new pane/producer must not treat its former
public source receipt as authority for the new native incarnation. Already
committed expense survives under the original owner; it is separate from the new
pane's live accounting view. A fresh source needs its own original request
readiness before new incurred usage. Replaying an inherited completed outcome
without that readiness is unavailable, not zero or a new historical charge.
Exact same-physical-source recovery remains subject to the native continuity
contract below. A graceful stop/start and a retained public selector do not
promise recovery of unsent outcomes or no-gap billing through process loss.

### Explicit same-native-source cold admission (server contract)

An ordinary persistent `agent/external/enroll` request can select:

```json
{"durable_source_resume":{"receipt":{"protocol":"external-source-activation/1","activation_id":"<64 lower-case hex>","observer_generation":"1"},"operation_id":"<64 lower-case nonzero hex>"}}
```

This closed input is mutually exclusive with `source_resume`, predecessor and
curated modes. Generation is canonical positive decimal text below the maximum
incrementable SQLite integer; numeric/leading-zero/unknown/null fields reject
before work reservation. Keep the exact operation ID for retries, never regenerate
it on ambiguous completion. These public selectors are not credentials.
Retained same-control anchors/fences must use their existing same-live path,
not cold admission to replace physical budgets or override memory retirement.
Only an exact already-published cold intent may retry within that control owner.
Pending cold grants cannot be borrowed by ordinary/warm replacements, helper
lookup or retained-anchor recovery. Timer-queue refusal before claim transfer
discards only the exact unexposed memory grant, not another durable winner.

The native worker freshly proves the SAME original socket producer/root/boot/
UID/kind/harness/session/ordered ancestry and exact accepted activation, then
reads the existing owner without namespace allocation. Prepared, expired,
retired, unknown legacy fence, different source or stale intent refuses. Actual
actor registration is followed by a REQUIRED exact observer claim before any
private reply: original lifetime/window/checkpoint/expense stay unchanged. Only
an identical own claim can reconcile predecessor+1; other newer rows are not
adopted. Inherited seen-instance digests prevent old-label/private-generation ABA.
Final publication/replay rechecks current ownership, store and the bounded native
suspend-aware boot clock without actor database work or ancestry traversal.
Failure discards only its unexposed memory grant, not another winner's durable
source. Stale callbacks cannot remove replacement reservations or authority.

Success returns `recovery:{"kind":"durable-native-source","next_sequence":1}`
and the exact claim's successor `source_receipt`. Exact published retry retains
its private handle. Replayed reports keep their original marker, counters, model,
origin/time and observed clock; only transport credentials change, after retrying
the original begin when its one-use readiness was consumed. Ledger duplicates
remain inert and distinct new expense adds once, without provider/action replay.

The shared persistent client selects this explicit path after an answered
same-live refusal, using its validated known public checkpoint as described above.
The real required worker also reads every source-owned committed immutable
observation partition in one read-only transaction. It independently validates
owner/model/project/category stream identity, deduplicates aliases and bounds
the source to65536 aliases/4096 unique streams. Missing/corrupt/foreign/legacy
mode or over-cap evidence refuses, without creating/migrating storage or emitting
expense. The same read transaction independently checks every retained completed
request's same-owner/event/request alias (bounded65536 plus one overflow row).
Deleting or mis-owning an alias cannot become a valid empty/partial snapshot.
No missing expense is synthesized from a request marker. Actor publication
preflights the complete projection plus reservations before adopting absolute
revisions; no replay is needed for an unreplayed model
and newer checkpoints/existing reset baselines never roll backwards.
Schema12 also stores one view-reset revision/counter fact per existing stream.
External `/reset-status` runs on the existing command worker, capturing at most
4096 current-root durable members at claim. All members validate and commit in
one transaction; later expense remains above that point. No expense event or
new stream is created. Older/duplicate resets cannot move baselines backwards.
Pending is not success: actor adoption requires the actual sealed write plus
the exact command/client/conversation/root/control/store and native-counter
snapshot. Failure preserves the live view; an already committed reset may still
be recovered after a lost callback or stale adoption. Cancellation cannot undo
that commit. A changed group topology/native snapshot reports unavailable
adoption rather than dropping late expense. Above4096 members refuses explicitly.
The cold source worker reads reset evidence in its same coherent transaction;
revision/counter corruption refuses readiness rather than inventing zero usage.
Every unreplayed model partition recovers its baseline before readiness, while
global totals and original report metadata/duplicate ACKs remain unchanged.
Migration from11 fabricates no reset and cannot recover lost pre-upgrade resets.

The native worker now prepares metadata only for a newly allocated ordinary
socket source, after real retained ancestry and native boot evidence. The digest
binds source/kind and ordered UID/incarnation ancestors through the root; no raw
native identifiers are stored. The 60-second window uses suspend-inclusive Linux
CLOCK_BOOTTIME with verified zero offsets and matching worker/current-leader/
leader-time-for-children namespace objects before and after sampling, or Darwin
mach_continuous_time with checked timebase conversion. The worker retains that
clock and actual boot UUID through acceptance, renewal and final cold publication
or replay. Linux checks namespace object identities around each sample using
bounded kernel metadata observations, with retained handles preventing inode
reuse. The verified offsets are immutable for an occupied namespace; sampling
does not reopen/read the offset or UUID files. A native read failure, namespace
change or rollback invalidates that original clock permanently. Concurrent
sampling refuses without waiting, and contention alone does not invalidate it.
A fresh clock cannot rescue a failed original claim. Unknown/offset clocks
produce no fabricated window. These checks establish same-boot source windows;
MMP durable TTL and reboot accounting remain separate qualification work. The original proposal and write outcome survive
worker return, without automatic retry. Optional preparation failure leaves
existing native lifecycle/reporting checks unchanged; abandoned work remains
Prepared and cannot activate the old namespace. Existing/curated source behavior
does not gain new activation attempts here. Actual successful actor registration
can seal one exact acceptance grant. A second off-actor worker commits its
prepared revision before releasing the retained reply in the healthy case;
native and publication phases share the 32-admission bound. Final publication
rechecks the exact registry/binding/producer/root/instance/deadline, and duplicate
or replacement-owner callbacks cannot release another reservation. Optional
metadata failure still yields only the existing lifecycle-only semantics, never
a durable-recovery promise. Original source metadata is retained across observer
rotation under a separate 256-slot lifetime/queued/physical-worker bound. Source
retirement closes acceptance immediately and queues one exact tombstone on the
existing off-actor persistence lane; acceptance and retirement I/O serialize.
Retirement is the logical source-authority boundary: an expired disconnected
observer lease can retire it while the actual producer/root remain alive. A
tombstone proves neither physical process exit nor an explicit vendor end event.
The original proposal/revision and destination remain fixed, stale observer
handles cannot retire successors, and only a successful worker proves a durable
tombstone. A failed original outcome stays cached. The bounded worker can
reconcile a lost receipt by reading the original key, complete proposal and
pre-CAS target revision in Retired state, without repeating the write. Receipt
inspection opens existing current-schema storage read-only; it cannot create or
migrate missing/legacy storage. Missing, changed, not-retired or unavailable
evidence preserves the original failure, never fabricated durable success.
If a read instead proves the original predecessor stage/revision/proposal is
still uncommitted, the same worker may make one separately cached recovery CAS.
Writer-side proposal/revision checks remain authoritative. Both outcomes stay
immutable; a lost recovery receipt can reconcile read-only, never cause a third
write. Changed/unknown state and exhausted recovery remain unavailable, with
native authority closed. This is finite metadata recovery, not callback or
provider replay, a new namespace or a fresh source lifetime.
Snapshot/control invalidation alone is not a native lifetime end and
does not write a tombstone. The explicit required server endpoint below is
distinct from unchanged logical deregistration. Automatic installed-client use,
renewal and typed cold-service recovery remain implementation work. Accepted is historical admission, not
current liveness, native authority or
a new RPC capability. Existing namespace-only activation refusal remains intact;
schema upgrade does not make full-service restart recovery supported.

`agent/external/source-end` accepts exactly `launch_token`, `generation` and
`external_session_id` on the authenticated capability-only Unix connection,
using the same exact producer/UID/session authorization as deregistration.
It requires one frame of at most 8192 bytes, with a request ID of at most 256
encoded bytes. Logical closure precedes bounded off-actor metadata work. Only
fresh worker inspection of the original exact tombstone permits a result:

```json
{"protocol":"external-source-end/1","retired":true,"durable":true,"generation":1}
```

This is a historical end acknowledgment, not physical death, renewed telemetry
or a general capability. The actor rechecks its registry incarnation, reservation,
original retired observer binding and native connection before publication.
End replies share the existing 32 pending enrollment slots, with one physical
publication per original source retained across resets/clones. The total
publication admission horizon is the existing two seconds; cooperative worker
custody continues until actual completion even if a caller disconnects.
Missing metadata, capacity, expired/stale publication or failed storage returns
an error even if logical closure already occurred. Worker failures expose
fixed bounded persistence-failure text rather than private SQLite,
trigger, schema or file-open diagnostics; internal cached errors are retained.
An identical authorized retry can inspect the original tombstone, never mint another mutation allowance or
reactivate a source. Legacy/curated/no-metadata sources cannot claim this receipt.
Synchronous-only dispatch rejects this method rather than performing actor I/O.
Pi15/OpenCode13 install the shared client's required-end path by default, with
no additional user enable command. `end()` accepts only the exact four-field
receipt above with the original captured safe generation; logical-only, malformed,
extra/duplicate-field, wrong-generation or lost replies remain unavailable.
Its one terminal obligation follows the existing at-most16 accepted callbacks,
refuses new ordinary admission, and caches the same end disposition for repeated
callers. A Pi terminal observation that already closed logically publishes end
before disposing its private handle; accepted lifecycle and durable end are
separate facts. Neither path waits on an end queued behind itself.
There are at most two exchanges within a single 5,000 ms monotonic publication budget,
not a new budget per caller or retry. Connection/helper/exchange phases use their
existing smaller limits, further narrowed by remaining time. Transport loss or
exchange timeout can open a fresh peer-verified connection to resend only the
SAME frozen original credential/generation/session end selectors. This never
enrolls, renews telemetry, resets observation sequences or grants a new server
write allowance. Protocol/RPC/peer-verification refusal and explicit detach do
not retry. Delayed replies remain transport-attempt fenced. The budget is checked
cooperatively; it cannot interrupt blocked OS calls or a suspended event loop.
A lost/exhausted acknowledgment does not prove the tombstone failed to commit.
The client does not persist credentials or provide a durable unsent-end inbox.
This supports finite same-service reply-loss recovery, not general outage or
full-service replacement. Server-native renewal, observer fences and explicit
cold admission are implemented separately above; automatic client consumption
is supported by the shared persistent client with source-wide committed
observation projection. Telemetry schema12 retains durable view-reset baselines;
cold recovery restores them with the committed source snapshot before readiness,
as specified above. Migration cannot recover reset baselines lost before schema12.
Other curated/helper clients are not silently upgraded to this source contract.

Adapters must capture begin readiness before each genuine new provider request
and associate its exact final outcome; missing readiness is a coverage gap, not
zero usage. Historical/resumed/fork-inherited completed events must not get new
markers. This contract is external-reported observation, not vendor billing
attestation. Discovery reports `request-bound-external-reported` only after an
actual durable request report. Existing enrollment/client support may still lack
usage producers; the automatic legacy-launch layout migration described above
does not qualify those vendor sources.
The shared fixed `harness-source` usage capsule accepts an optional `harness`
selector for `pi`, `opencode`, `claude`, `codex`, `copilot` or `cursor` (omitted
means the installed Claude contract). It projects only the fixed
`agent/external/curated-usage-begin/end` methods. A genuine direct-child helper of
an already durably mapped native producer can use these typed receipts, including
socket-enrolled sources. The daemon still proves the exact parent, UID, original
observer witness/generation/session and pane-root ancestry; the selector grants
no source authority. Unknown or retired harnesses are unavailable. Accounting
work does not change Pi presentation ordering or gain heartbeat rights. This
common plumbing does not provide a vendor counter callback, import historical
outcomes or install an unavailable source.

Declared curated Claude sources can use `agent/external/curated-usage-begin`
and `agent/external/curated-usage-end` through the fixed `harness-source` argv
capsule operations of those names. Public fields are original generation,
observer witness, session and opaque request marker; end adds normalized outcome
ID/time/provider/model/counters. No private capability, PID/project/epoch/endpoint
or general-method selector is accepted. Exact sender-confirmed native helper,
direct-parent creator, pane-root incarnation, mapped namespace and deadline
remain required. No new producer/freshness/presentation/lease is allocated.
Provider and model labels on usage-end are bounded inert metadata, not opaque
source selectors: cloud punctuation such as `@` is retained exactly. Blank,
over128-byte UTF8, control or bidi-control labels are rejected. Session/request
IDs, witnesses, native qualification and fixed operation grammar are unchanged.
Curated usage and heartbeat callbacks narrow only the indexed UID/harness/session
candidates by their exact original observer witness. Two distinct creators with
the same session label keep separate accounting and can use their own receipts;
tuple-only generic helper discovery remains ambiguous. A foreign receipt still
fails native parent/root checks, and a new creator cannot import completed history
without genuine new request readiness. This is isolation, not cross-process
resume/fork continuity or permission to mint markers for inherited events.
Begin captures actual creator cwd and original origin on the existing worker;
end shares atomic ledger and accounting reservations, with worker-published
durability. Wrong-parent/fake result/capacity rejection releases budgets without
expense or lost original readiness. Actual committed expense can settle after
native authority changes, without giving the stale helper a durable receipt.
CLI failures return fixed accepted:false/durable:false; success rebuilds only
typed public receipts. This is a common reporting primitive, not vendor callback
association or exhaustive spend certification.
`agent/external/curated-usage-gap` is a separate Claude-only diagnostic method.
Its parameters are `harness: "claude"`, original `external_session_id`,
`generation`, `observer_witness`, and one fixed `reason`: `request-readiness`,
`finalized-counters`, `durable-acknowledgment`, or `capacity`. The fixed
`harness-source` capsule uses `operation: "curated-usage-gap"` and the same public
selectors/reason, without a harness override. Unknown/duplicate/extra fields and
arbitrary vendor text are rejected. Original direct-child helper/creator/root,
UID, generation/witness, current binding and worker/actor deadline qualification
remain mandatory. A matching `{ "observed": true, "reason": "..." }` acknowledges
only this diagnostic; unavailable CLI output is `{ "observed": false }`.
An accepted diagnostic remains visible for its current observer epoch even after
later valid reports. Explicit observer rotation resets this ephemeral state.
The operation cannot allocate/restore a source, charge or erase expense, change
presentation, refresh heartbeat proof or renew a lease. The installed sender
coalesces at most four fixed pending reasons; later genuine observations may
redisclose after earlier custody settles. There is no timer retry or durable
diagnostic spool, and loss of the diagnostic receipt is not proof of non-delivery.

The common curated SDK adapter binds the portable core to fixed original-observer
usage capsules. Its caller owns the exact admitted lifetime and fixed helper
runner; it captures public selectors once and queues at most16 operations. Stop
or lost original receipt identity is permanent, including queued work and late
ACKs. Known committed ACK replay is local after stop, while an unacknowledged sent
report retains unknown-delivery semantics. Strict bounded JSON rejects duplicate,
unknown/private fields and unsafe integers. The literal runner launches no vendor,
selects no arbitrary RPC and installs no vendor request/counter producer.
Claude revision2 also sends normalized classic lifecycle states through the
existing fixed `harness-event` stdin helper. Six original public selectors are
captured once; up to16 pending exact-object capture tickets allocate presentation
order before downstream waits. Old completion cannot overwrite a newer state,
and stopped/replaced observers cannot borrow a newest binding. The static
automatic title is `Claude`, subordinate to user pins. Stop suggests readiness,
not retirement or a promise against continuation. Generic presentation does not
renew heartbeat freshness. Neutral helper `{}` remains unverified submission,
not delivery/lease/expense ACK. Changed revision1 source inputs remain frozen;
the rest are hash-guarded for exact same-helper upgrade authority.
The compiled Claude module now includes a documented main `turn.step` producer:
it reserves at most16 active observations, hashes pinned session/turnId/index,
obtains native readiness and delegates the original generator once unchanged.
Only matching final SDK usage is reported; chunks/answers/tools are never read
for telemetry, and errors/cancellation remain unchanged. Input includes SDK
uncached plus cache-read/cache-create; output is the SDK count. Provider is
labelled `unavailable`, reasoning unknown, and response model comes from usage.
Null/missing/unsafe usage remains unavailable; SDK explicit zeros are retained.
The first admitted request timestamp keeps immutable replay stable. Module source
support is not bootstrap installation, vendor enablement or exhaustive billing.
Claude revision6 shares sixteen slots across active request producers and pending
final normalized outcomes. After both immediate ACK attempts fail, a later genuine
main step retries at most one retained original report before its own delegate.
Failures rotate without eviction; pending retries serialize and repeated markers
cannot multiply obligations or change their payload. Pressure refuses only new
telemetry, never vendor delegation. Original readiness/source/time/origin and the
exact still-live observer are retained; changed readiness cannot select a new
source. Child/unknown callbacks do not retry, missing/cancelled usage creates no
pending final report, and stopped/replaced/clear/negative-proof epochs cannot
carry outcomes to their successors. Only normalized counters/selectors are kept,
not answers/chunks/tools. No timer or durable outbox is added; without a later
qualified main step or after owner/process/reload loss, delivery remains unknown.
Public SDK `session.start` marks load/reload, not clear/resume/branch; session IDs
and the plugin JSON store do not attest native cross-process source ownership.
Actual restart/resume/fork continuation and durable outcome recovery remain
unqualified, rather than importing inherited history under a fresh namespace.
The installed revision-9 shared client exposes `beginRequest(id)`,
`endRequest(ticket, normalizedObservation)` and `abandonRequest(ticket)`.
The injected request core requires neither Node Buffer nor DOM TextEncoder and
retains the 128-byte UTF-8 identifier boundary. Transport adapters still own
their platform dependencies; this is not installation of a curated usage hook.
Exact revision-8 request and transport snapshots remain upgradeable.
Tickets are immutable client-instance-local objects; copied or successor tickets cannot
select credentials. Up to128 active tickets and16 serialized transport operations
are retained. A separate completion-FIFO cache holds only the newest128 settled
receipts, each containing immutable normalized comparison evidence and a known
durable ACK. The duplicate completed report object is released. Cache reads do
not refresh retention. An evicted
ticket returns unavailable locally; it never re-begins or resends historical
accounting, undoes incurred expense, or evicts an unacknowledged request. This
is a finite in-memory replay horizon, not a durable receipt guarantee.
Unknown fields, unsafe/negative/overflowing counters and invalid
subsets reject before transport; callback selectors are captured once. At most
two attempts restore the same original marker and resend the same frozen report.
Only a typed durable ACK marks delivery; retry after a known ACK is local/inert.
Unsent abandonment is terminal and cancels queued/restoring work without sending
or resurrecting it. Abandonment during a report attempt returns in-flight rather
than claiming loss; abandoning an earlier unacknowledged attempt discloses unknown
delivery. It never undoes committed expense or invents zero. No generic RPC,
transcript import, provider retry, vendor launcher or extra accounting-enable
command is supplied by this client. Vendor adapters must still associate actual
before-request and finalized outcomes correctly.
The ordinary Pi revision13 producer adds a telemetry-owner-only finite scheduler,
not a generic request-core retry bus: one unreferenced timer and one queued/running
recovery operation, initial plus three calls across all callback/timer triggers.
Offsets250/1000/4000ms and an absolute5000ms monotonic dispatch horizon never reset;
in-flight completion is not time-guaranteed. Every retry preserves the original
client-local ticket, marker, source witness, admission UTC, origin and frozen
incurred report. Failure/teardown/stale ownership fences future work, while an
in-flight durable ACK may settle only its original obligation. No new provider
request, lifecycle baseline, source namespace or successor ticket is invented.
The process-wide active-plus-pending128 bound reserves before asynchronous begin;
only durable historical dedup evidence is pruned. Full pending capacity refuses
new telemetry, and closed/exhausted obligations may saturate capacity until
process exit. This is truthful unknown delivery, not a durable no-gap outbox.
Helper EOF is not creator death, but creator survival alone cannot keep an observer
fresh. The finite 60s lease may expire under a living creator; this is telemetry
expiry, not a process-death declaration. Public helper-observe callbacks still
need the original generation/witness and native creator relationship; they add no
socket, client, observer, renewal, retirement or usage rights.

`agent/external/curated-heartbeat` is a separate freshness observation, not generic
presentation or caller lease renewal. Its only fields are fixed harness `claude`,
original positive public generation/witness, `external_session_id`, and positive
JS-safe `sequence`. Existing bounded native helper admission verifies the actual
direct creator, exact retained source/root, current sender and original epoch.
Only declared parent bindings accept it; sockets/legacy launch, foreign/stale/
retired work and arbitrary fields reject. The reply is only
`{"observed":true,"sequence":N,"changed":true|false}`. Higher sequences stamp
monotonic time; equal latest replay returns `changed:false` without refreshing
time, and older/invalid sequences reject. It changes no presentation, accounting
owner, client/socket role or lease itself. Daemon idle maintenance can renew the
60s lease while native creator/ancestry are live and the proof is under30s old;
parent survival without recent proof cannot renew, and source death overrides
fresh proof. Loss eventually expires telemetry within proof-window+lease grace,
not a vendor process-death declaration. Late proof cannot revive a retired fence.

The fixed `harness-source` argv helper also accepts a strict public proof capsule
with `operation:"curated-heartbeat"`, session/generation/witness/sequence. It fixes
the heartbeat RPC/harness, never accepts TTL/role/credential/method selectors, and
strictly projects a matching observed/sequence/change receipt or
`{"observed":false}` on unavailable delivery. Only an exact UID-authenticated,
matching-ID forbidden error envelope is projected as
`{"observed":false,"terminal":true}`; transport/deadline, malformed/ambiguous,
rate-limited and other errors remain unavailable, without raw daemon diagnostics.
Other helper consumers remain success-only. An isolated real SDK `$.clock.after`
fixture pins original public fields directly after actual conversation admission,
runs outside callback cadence and drives the built helper/native actor freshness
path. A second isolated fixture runs the shared rendered source through actual
`$.clock.every` callbacks and three distinct short-lived built helpers, requiring
sequences 1–3 on the original native creator/epoch with no client initialization.
The shared source uses a fixed absolute helper, projected session metadata,
1–10s periods, 3s helper timeouts and one in-flight helper with no pending queue.
It pins original public selectors, validates bounded public receipts, keeps
results/output private and never re-enrolls after unavailable telemetry. Tests
preserve exact middleware results/errors and cover overlap and transport failure.
An additional actual SDK fixture uses its original built-helper admission receipt
as the successor's predecessor, rejects an old-epoch proof and delivers three
recurring successor proofs on one native run at epoch2. No predecessor generation,
PID, bearer token or client initialization is injected. It still holds SessionStart
open: this is literal SDK/helper handoff qualification, not actual module reload
or installed/post-start vendor lifetime qualification.
Two additional actual SDK fixtures import the one-slot lifetime owner and use
owned initial/successor source variants. Repeating the source call produces no
second admission/timer; three proofs still belong to one native run/epoch, then
the caller stops its exact SDK timer and clears its public owner receipt. These
qualify SDK import and local ownership/cancellation, not an installed reload or
persistent module policy. The owner keeps one exact pending ticket and one active
public receipt/timer, rechecks after projection/inspection, and closes before
cancellation so late/queued work cannot reopen it or schedule more helpers.
Throws/rejected cancellation and missing owner scope stay neutral. Stop is not
daemon retirement or a process-death declaration; already-started helper work can
still settle, subject to native generation/writer/deadline/lease fences.
The exact bounded heartbeat rejection `{"observed":false,"terminal":true}` closes only the
still-current owned ticket after transport: receipt removal precedes cancellation,
queued callbacks cannot launch helpers, and later same-owner source calls cannot
fall back to initial enrollment. Transport failure/malformed replies do not imply
this terminal acknowledgment; the helper's plain `{"observed":false}` fallback is
retryable and preserves the owner/timer. A production-built-helper/client fixture
qualifies absent sockets, malformed public receipts and rate-limited errors,
followed by valid original-epoch proofs with no re-admission, then explicit
forbidden closure; it is reply-handling evidence, not native/vendor attestation.
Successful fresh/replay proofs keep the original
selectors; unowned fixture cadence and vendor results remain unchanged. Installed
Claude revision4 includes this fence with frozen revision1–3 artifact history.
The literal module entry adds only metadata-projected main classic start/end
wrappers. A real SDK cross-callback probe reserves/releases one exact pure ticket
between Setup and SessionStart without allocating authority during Setup; a second
fixture loads the production rendered entry/siblings and delivers five actual
native helper proofs. A test-only hold keeps init-only alive and supplies no
session/PID/token/enrollment bypass. Module lifecycle regressions cover changed-ID
replacement, delayed old starts/ends, matching end before start or helper completion,
child/foreign/unknown filtering and exact results/errors. Native session identity
and billing still require their independent contracts; same-ID reset/reload and
persistence are not inferred. These fixtures do not certify installed, post-start
vendor lifetime or actual clear/resume/fork operation across supported releases.
The init-only fixture deliberately holds SessionStart open while timers run:
this proves the actual recurring API and daemon renewal, not timers surviving
SessionStart return, a deployed adapter, module reload/new/resume handoff, full60s
wall-clock idle lifetime, or accounting. SDK timers stop on module reload; that
is not daemon retirement or replacement authority.

An opt-in Linux acceptance on locally available Claude 2.1.289 extends the
separate model-free post-return command probe through seven actual SDK 10-second
proofs. The autoloaded compiled graph has only its owned offline command/return
marker added; enrollment, selectors and timer code are unchanged. SessionStart
returns before that command holds the creator for a full 60-second wall-clock
window. The production daemon timer side-effect worker fires normal idle cleanup,
keeping the original native epoch and finite lease live beyond its initial 60s.
A bare actor alone only queues timer effects and is not this maintenance workflow.
No synthetic clock/lease mutation establishes the idle result. The command answers
itself without provider work. This qualifies real SDK post-return timer retention
during an offline command hold, not quiescent interactive idle, reload, cross-process
continuity, all vendor versions/platforms, or billing.

Another native acceptance uses bare bootstrap's installed module bytes unchanged
in an ordinary Node SDK-shaped host. After callback return and one valid native
original-epoch proof, deterministic 31s proof aging plus lease expiry retires
telemetry while the exact creator is still alive. A later actual built helper
returns terminal authorization rejection; the installed owner cancels its timer,
withholds queued helpers and same-owner re-admission, and preserves middleware
results. The living namespace remains fenced until actual producer exit, while
the pane shell survives. This is deterministic loss/native rejection evidence,
not real SDK cancellation/reload or wall-clock expiry evidence.

An additional ordinary Node SDK-shaped fixture loads the same rendered module,
accepts the exact unchanged middleware result and records callback return before
any of three native proof connections. It runs normally in a pane with only
standard routing discovery, no fd3/launcher credentials or admission bypass.
The actual built helper and Unix actor bind one exact native producer/epoch.
After simulated 31s proof aging and lease expiry, daemon policy retires telemetry
while the real producer is still alive and retains the fenced namespace. Actual
producer exit then prunes it even though the pane shell remains alive. The clock
aging is deterministic, not a full wall-clock idle test; this SDK shim is not
qualification of actual Claude timers after SessionStart return or deployment.

The core primitive is also used by installed persistent clients. Offline installed
Node qualification exercises real Unix sender evidence, a positive stable run,
fresh observer epoch, rejection of a superseded observer on its still-live socket,
and successful successor publication/retirement across all six protocol labels.
These shared-client checks are not six vendor-loader or live-service certifications.
Exact current-binding reload is independent of accounting-store availability;
missing-binding recovery has the stronger same-live-source contract below.
Actual adapter consent/disabled policy, arbitrary shared-daemon association,
daemon-replacement recovery and macOS execution remain separate limits. Enrollment
alone grants no usage coverage: supported request-bound reports must be independently
accepted before coverage changes. Ordinary persistent and primary-only legacy launch
paths keep separate authorization; no generic parent-enrollment or launcher fallback.

#### Ordinary persistent-producer enrollment (implemented slice)

`agent/external/enroll` accepts `pane_id`, `harness` (`claude`, `codex`, `copilot`,
`opencode`, `cursor`, or `pi`),
`version`, `external_session_id`, `display_name`, bounded `observer_instance` and
`observer_kind: "persistent"` over an uninitialized same-user Unix connection.
First enrollment omits `predecessor_generation`; replacement supplies the exact
positive generation returned for its current predecessor. Neither field grants
authority or replaces the native root/producer/writer evidence.

Optional `source_resume` is exactly `{observer_witness, generation}`: a 64-byte
lower-case hex witness and positive JS-safe generation from a previous accepted
receipt. It is supported only for a persistent socket producer whose original
native source anchor remains active in the **same control service**. It is not
daemon/service replacement recovery. Fresh writer/UID/creator incarnation/root
and ancestry proof are mandatory at both prepare and settlement. Same-instance
recovery retains its original predecessor field; a new successor supplies the
current receipt and exact current predecessor, never a guessed newest value.

For an exact CURRENT unretired binding, the selector narrows existing lifecycle
retry/rotation without requiring a usage store or successful mapping lookup.
Same-instance retry returns the same handle; a new unretired instance uses its
exact current predecessor and normal fresh-handle rotation, with no `recovery`
field created by that rotation. Same-handle retry of an already recovered owner
preserves its original receipt, including the existing recovery field, without
another projection reset or sequence rewind. Original accounting ownership/reporting durability stays unchanged; this
does not enable usage, upgrade a fallback owner or restore any namespace/baseline.
The prepare-time mode and native/current-owner proof are rechecked at settlement;
a vanished live binding cannot fall through to a weaker mode. Exact accepted
normal-transition input is retained for lost-reply retry while its result is
current, independently of whether a durable projection was recovered.

Missing-registration durable recovery adds only `recovery: {kind: "same-live-source", next_sequence: 1}`
and returns fresh private credentials/public witness/generation, observer epoch
advanced by one, and the original logical run/accounting source. Reset producer
presentation sequence only once when adopting that changed typed receipt, not
when replaying its identical response. Exact accepted input can retry while its
result's binding is current; it does not rotate again or refresh the lease. Bare
same-instance packets cannot retrieve recovered handles. If a second registry
loss removes that binding before the new receipt is known, retry of the old input
fails `source resume retry unavailable`. No shadow credential/projection or newest
lookup reconstructs it. A known current receipt can qualify another recovery.

Active registry loss without explicit resume, retired sources (even with a new
instance label), missing service anchors, mismatched sources, root/producer
replacement and stale/expired writer evidence fail closed. Source anchors are
memory-only, bounded at 256, share the existing descriptor budget and are fenced
synchronously by all ordinary rotations and central retirements.
An exact retained ancestor exit also retires the source and drops only the
anchor's ancestry reference, even if disposable registrations already vanished.
The surviving creator/root identity and retired-instance fence stay inert until
actual endpoint end: a new label cannot revive them, and no durable mapping or
expense is deleted. Diagnostic refresh cannot undo retirement or reattach proof.
Shared bindings/work may still hold descriptors; quota is released only on the
last legitimate reference drop. Cleanup uses existing nonblocking native polls,
not actor-side native walks/SQLite or an expiry-equals-death inference.
Snapshot/session replacement invalidates every retained source, including one
whose registration was already lost; it cannot use registry-only resume. The
single checked control-service generation allocator covers socket/curated
initial admission, primary launch, ordinary rotation and explicit resume. It
does not reset with registrations, preventing stale presentation owner aliases
or one recovered source clearing another live source's status/title.
Accounting projections, original readiness reservations and pane reset baselines
also remain under their single existing control-service owners, not under the
disposable registration facade. Registry loss preserves unreplayed stream/session
totals and pre-loss pane resets. Old completion/cancellation cannot consume a new
service's coincident numeric reservation; full owner replacement remains outside
recovery even when its storage worker already committed real expense.
Existing initial, ordinary rotation and unresumed identical retry reply shapes stay unchanged.
An existing accounting mapping without a retained authority also rejects bare
initial/changed-instance packets. Mapping novelty comes from the same SQLite
transaction, not a guessed lookup. A mapping committed by an initial admission
that never published remains inert: later initial retry fails
`same-live source activation unavailable`. No row deletion, alternate owner or
historical recharge bypasses that conservative availability gap.
The original accounting `source_witness`, admitted time/project and immutable
report clock remain distinct from the observer receipt and are never rewritten.
A durably recovered fresh Pi owner permits first actual `usage_gap` at sequence 1 as
diagnostics only, inheriting a fixed prior gap reason; no fake SDK start or old
lifecycle outcome is introduced. Never-received usage and cross-process/repeated
reset replay guarantees remain outside this bounded contract.
These six labels describe shared persistent-producer API eligibility, not proof
that a vendor adapter is installed, loaded, enrolled or has accounting support.
They are not executable/vendor attestation. Unknown/case-alias labels and retired
Gemini reject before admission reservation. A helper/server label cannot grant
initial short-lived callback enrollment or shared-daemon client/session association;
those require their own stable-producer and session contracts. Generic enrolled
presentation remains available; ordinary usage remains explicitly unavailable.
The pane hint selects a candidate; native ancestry must prove it. No supplied
PID, parent PID, launch token, idempotency key or general control target is accepted.
The producer must be a distinct descendant of the pane root. A sender at the
root's own PID is rejected before admission reservation and by native observation,
even if the root shell has replaced its executable with `exec`. This boundary is
not an executable-name or vendor-attestation check.
Linux sender credentials are collected with the same read that consumes bytes;
all segments must name the retained live socket origin. Inherited writers,
missing/truncated/foreign ancillary data and passed descriptors cannot qualify.
Received descriptors are closed; ordinary UID-only control bytes are unchanged.
Linux listeners enable collection before accept for immediate first-frame sends.

Native observation runs off actor with at most 32 pending admissions, an 8192-byte
frame/4096-byte metadata bound, and a cooperative 2s admission deadline. Native
syscalls are not hard-cancelled: reservations remain held until work completes,
and late results reject. Actor settlement rechecks exact root/producer/connection
and releases reservations even if the response owner disconnected.

Linux workers retain exact ancestor pidfds through the pane root using bracketed
native parent/birth/UID evidence. The socket-original producer anchor is never
replaced by a numerical PID reopen. Retaining the whole chain rejects intermediate
ancestor exit even when the producer, its immediate parent and pane root survive.
Actor settlement and live authorization, idle renewal and read-only discovery,
title and status projection poll these lifetimes without actor procfs ancestry
walks. Pending observations and live registrations share a 512-ancestor descriptor
budget; exhaustion rejects without evicting current runs. Capture's cooperative
100ms total budget is inside the overall 2s admission deadline. Failed work and
retirement release their witness ownership; in-flight clones retain their reserved
capacity until last drop. Same-run retries/observer rotation keep original ancestry.

Producer ownership is now typed: an original socket lifetime and a verified
parent lifetime cannot be substituted just because native UID/PID/start metadata
matches. Helper work retains the exact source owner; ordinary socket capability
use, observer freshness, idle renewal and retry/rotation lookup remain
socket-kind-only. A verified parent may provide live native facts but cannot
authorize even the matching creator's socket or private handle, attach an
observer, or extend a lease by construction. Type separation itself grants no
registration; the separate declared creator admission above is the only parent
constructor path in this slice and is not SDK/deployment/continuity completion.

Retired tombstones may acknowledge only their existing inert end/shutdown receipts
with original producer/writer proof; they retain no ancestry authority. Native
capture and final lifetime polls are not an atomic tree snapshot or atomic with
actor publication. Exit immediately after a final check remains possible; later
projection/authorization rejects dead witnesses. This is not executable/vendor
attestation, cross-user ancestry admission or macOS qualification.

Success returns one private `launch_token`, `generation`, public `observer_witness`, stable `run_id`,
`observer_epoch`, `observer_instance`, `agent_id`, exact
external session, `registered: true`, `controls: []`, and the existing 60s lease.
Identical live same-instance retry returns the same handle/identity with the same
original predecessor witness. A replacement instance against the current
generation receives a fresh handle/generation/observer epoch and resets its
presentation sequence owner, while run/agent/accounting provenance stay frozen.
Old handles cannot affect the replacement. Up to 128 instance identities remain
fenced for the live run; exhaustion rejects new replacement, never evicts stale
IDs or disables current-instance retries. Competing replacements cannot both
publish from one predecessor, and retired instances cannot reclaim the run.
Metadata conflict rejects. The lifecycle/presentation RPCs also require the same
kernel-qualified producer and sender. Handle possession alone is insufficient.
Producer exit retires telemetry independently of its surviving pane shell.
Ordinary leases renew from the existing daemon idle-maintenance owner while a
verified observer socket and producer both remain live; no callback heartbeat
frequency is required. Concrete adapter EOF/Drop releases observer health exactly
once, independently of retained connection clones. Up to 16 weak qualified
observer endpoints permit reconnect without holding socket descriptors; old
connection closure cannot erase a healthy observer. When every observer is lost,
automatic renewal stops and the last lease can expire even with a live producer.
Explicit primary-launched leases keep their existing caller-renewal contract.
Read-only discovery metadata applies the same rule without renewing or retiring:
overdue qualified connected observers remain visible until maintenance catches
up, while a dead ordinary producer disappears even before identity retirement.
Browser refresh may reconcile lifecycle before projecting its snapshot.
External rows expose server-derived `telemetry_health`: `enrolled` for a live
qualified observer, `connection-lost` for a missing observer within its remaining
lease, `awaiting-first-proof` for an admitted curated source that has never
supplied native freshness proof, and `lease-active` for a legacy caller-renewed
launch. Pending proof is neither live observer attestation nor renewal authority;
observed proof expiry still reports loss. This is separate
from the last vendor-reported `status`; connection loss does not mean completion
or producer death. Browser details and agent discovery include the same health
and `usage_coverage`. Ordinary runs initially show
`unavailable-source-continuity`; an actually committed supported request report
enables `request-bound-external-reported`, and a committed ordinary OpenCode
finalized-message report enables `completed-message-external-reported`. Legacy
reports use `external-reported`. None proves exhaustive invoice coverage.
Enrollment's `usage: "unavailable-source-continuity"` is an initial
capability/coverage disclosure, not a blanket claim that accounting RPCs are
absent. Reporting still requires original native readiness/association and a
durable mapped source; missing continuity must never be billed under a freshly
allocated replacement.

#### Installed-source assembled evidence boundary

The offline four-harness matrix serves actual installed helpers over the
production authenticated Unix framing and `UnixOriginStream`, with kernel
current-writer/direct-parent/pane-root qualification. Child-owned phase barriers
carry only inspection bytes. They do not submit enrollment, request readiness,
usage completion, launch tokens or native identity from the parent. A bounded
read-only audit wraps the qualified stream and rejects content/PID/capability
fields in real helper ingress; it does not transform or synthesize requests.
Every connection remains uninitialized with no control client. Browser lifecycle
keys remain unavailable for external rows, while Enter focuses the bound pane.

Actor-task extraction at each inspection barrier retains the same runtime
service, roots, source state and ledger. It is not daemon replacement or renewed
source enrollment and provides no restart/source-resume guarantee. Claude's
SDK-shaped shim follows installed loader metadata, preserves callback results,
emits synthetic final outcomes from the child and checks local timer shutdown;
it is not actual vendor loading. Native creator-exit reconciliation separately
retires that source. Classic Codex/Copilot/Cursor exact original SessionEnd
retirement is checked while the creator remains alive. Supported synthetic
current-request accounting and unavailable classic accounting stay distinct.

#### Classic Copilot command callbacks

`copilot-local-command/1` is a distinct `command-hook` creator declaration for
classic CLI camelCase stdin, not an SDK invocation-context alias or Codex/Claude
relabel. It accepts startup/resume/new boundaries only, using native direct-parent
and pane-root proof on uninitialized same-user Unix ingress. Session and routing
labels grant no authority. An original `copilot-local-hooks-1` first-epoch source
can receive `agent/external/copilot-observe` with exactly `pane_id`,
`external_session_id`, `event`, and positive safe-integer millisecond `timestamp`.
The indexed session selects one candidate; native writer/retained original
creator/root and current generation remain mandatory through actor settlement.
Only bounded async admission supports it; initialized/remote/general control do
not. Fixed helper stdin is strictly bounded64KiB/250ms; loss returns neutral `{}`.

The separate Linux `agent/external/copilot-paired-hook` method is internal to
the fixed native relinker and the extension's route helper. It carries the normalized event, safe-integer
timestamp, event and external session IDs, current pairing generation and
receiver instance, plus a boundary only for `sessionStart`. The receiving
server independently qualifies the Unix writer, its live managed daemon
ancestry (through the extension host for the route helper), and the current
pairing. The wire fields cannot authorize admission. Success
returns `copilot-paired-hook/1` with `durable: true` and the exact event ID,
external session ID, generation and receiver instance after durable publication.
An exact retained retry on a successor can acknowledge the same event without
repeating its lifecycle transition. A permanently unapplicable transition, such
as a timestamp tie with a distinct event ID, returns `copilot-paired-hook-gap/1`
with `durable: false` and the same selectors only after its gap has been recorded
durably. That result drains the entry without claiming it was applied. Other
errors, uncertain storage outcomes and missed replies leave the entry pending.
If the bounded relinker exits with pending entries, it records
`spool-delivery-window-exhausted`. A subsequent qualified classic callback can
resume delivery. After selecting an eligible receiver, an extension route probe
can also retry the oldest queued entry once, without launching a relinker or
changing its launch marker. This path does not enroll a pane or renew an
observer, and supplies no usage counters or accounting authority.

The Linux managed extension uses the separate internal `copilot-paired-attach`,
`copilot-paired-pulse`, `copilot-paired-terminal` and `copilot-paired-usage-gap`
methods under `agent/external/`. These use `pairing_generation` in place of
`pane_id` and bind the observer to the classic run, epoch and native writer.
Successful replies echo the selected generation. A durable terminal reply
acknowledges the shared canonical ledger; a same-owner checkpoint is visible in
receiver totals only. `agent/list` rows use `source_scope: "server"`, null pane
and window, and an empty `controls` array. The row reports pairing generation,
observer epoch and original/current receiver identities; it does not identify
which client requested the work.

The direct installed entry retains the read-only startup retry introduced in
revision5. It validates inert ordinary routing before importing/joining the SDK;
missing/invalid routing starts no SDK work or timers. Configured hints still grant
no native authority. Attachment retries occur only during a
finite startup window: at most32 attempts start within15seconds, serialized with
500ms after unavailable results and a3second transport bound. Shutdown fences a
late result before pulses start. First success ends attachment retries. This does
not establish a provider-dispatch barrier or native enrollment by itself.

The adapter-only native method `agent/external/copilot-terminal` accepts exactly
`pane_id`, `external_session_id`, `generation`, `observer_witness`, `observer_id`,
`call_id`, `model` and `counters`. The original first-epoch source and an already
published concrete pulse owner are required. The bounded worker proves the
actual writer matches that retained process before storage; actor settlement
rechecks current source/instance. Retirement and epoch replacement revoke queued
instance snapshots before later storage dispatch, independently of process
liveness. Already native-admitted expense survives later retirement; stale
settlement still receives no ACK. Caller UID, project, observed_at, provider,
paths, text and cost are not accepted. Input/output must be explicit safe
nonnegative integers; optional cache/reasoning categories remain unknown and
must fit inclusive totals.

Actual canonical storage publication returns `accepted`, `durable`, `applied`,
`revision` and coverage with source `terminal-observation-external-reported`,
origin `unattributed` and `reasoning_known`. Duplicate reporters acknowledge the
original expense without receiving another owner's pane checkpoint. Native
retirement can withhold a stale ACK while retaining actual incurred expense.
Terminal delivery does not refresh pulses, leases or presentation and cannot
manufacture a pre-request marker. The owned revision7 client automatically
projects only live assistant.usage per-call metadata after an actual positive
pulse ACK. It hashes the full source-session/sequence/usage identity, preserves
unknown subsets, bounds queued records/retries and reports fixed coverage gaps.
Bootstrap defaults only a missing supported activation leaf while preserving
JSONC and authored policy; neither activation nor terminal delivery proves
original pre-request/project provenance or actual vendor loading.

`agent/external/copilot-usage-gap` uses the same original selectors and concrete
observer proof, replacing call/model/counters with one fixed `reason` from
`missing-identity`, `counters-unavailable`, `invalid-counters`, `queue-pressure`,
`delivery-unavailable`, `observer-lost`. Gaps are sticky, constant-size metadata.
Source rows distinguish `terminal-observation-external-reported-unattributed`
from `partial-terminal-observations-unattributed`; neither promises complete
coverage or a known original request project. This is adapter ingress, not a
manual accounting-enable workflow.

`agent/external/copilot-attach` accepts exactly `pane_id` and
`external_session_id` on the same bounded uninitialized Unix ingress. It returns
the existing original `external-agent/1` public observer response only after
the worker and actor revalidate socket writer, direct original creator, native
pane root and unchanged first epoch. It neither enrolls a missing candidate nor
rotates/adopts a successor. Repeated attachment is time-inert: no freshness,
lease, presentation, accounting or client-role mutation. The owned user extension
writes this request itself, so an intermediary helper cannot accidentally be
treated as the original native creator. Its reply parser accepts only the exact
public response, bounded framing and unique JSON keys. Installation does not
enable extensions or establish continuous observer/accounting capability.
Before writing, the extension checks private socket-directory/socket ownership
and its fixed executable reference, then requires the existing bounded
`harness-peer` native UID acknowledgment on the borrowed descriptor. Path checks
alone cannot qualify a daemon peer. The checker writes no socket bytes and
grants no enrollment or observation authority.

`agent/external/copilot-pulse` accepts only `pane_id`, `external_session_id`,
`generation`, `observer_witness`, `observer_id` (64lowercase hex instance nonce),
and `sequence` (positive safe integer). Every call uses common bounded native
parent/root/writer and original first-epoch proof. One retained kernel extension
lifetime owns the nonce/counter; reconnections require the same live native
PID/birth/parent record, never a payload PID or Arc/socket identity. A different
living child or new nonce cannot replace it. After proven owner death a new
native child may start a different nonce at counter1 under the same original run.

The result is exactly `{observed:true,sequence,changed}`. Equal sequence is an
inert ACK retry, lower sequence rejects, and only a greater counter updates the
extension's local monotonic proof time. This separate proof expires after30s or
native writer death. Classic timestamps, presentation sequences, expense and
registration identity remain unchanged. Existing daemon maintenance may renew
leases while this proof and the original creator/root are live. The installed
loop sends at10s intervals with one outstanding exchange and the same counter
until its typed ACK; terminal refusal/shutdown stops it without reenrollment.

Allowlisted facts are userPromptSubmitted/preToolUse/postToolUse (running),
permission_prompt (approval-wait), elicitation_dialog (input-wait), agentStop (ready),
unrecoverable errorOccurred (interrupted), and sessionEnd (exact retirement).
permissionRequest is not waiting proof. Stop with active continuation and unrelated
notifications are inert. No title, prompt/tool/error text, transcript path,
credential, PID, counters or caller-selected state is transported. Shared native
ingress ordering serializes complete settlement. Identical replay is time-inert;
stale or conflicting tied timestamps reject rather than inventing a turn ID.
Exact old /clear end cannot retire another session. Callbacks cannot adopt rotated
epochs or allocate a missing source. Creator death/root loss still retire through
the shared maintenance owner. Idle silence is not continuous observer proof;
concrete pulses can preserve finite health while the writer and creator live.
Shared preexisting daemon association and genuine pre-request/project origin
remain unqualified. The supported direct-source subset has terminal accounting
with explicit unattributed origin and bounded coverage gaps. Bootstrap reports
its captured activation decision and unverified/unavailable accounting state;
it does not redirect exporters, enable capture or create enterprise telemetry
policy. These are integration capabilities, not a vendor-loading attestation.

#### Qualified helpers for existing ordinary producers

Cursor's distinct `cursor-local-command/1` declaration uses `command-hook` and
the literal `session-start` callback boundary, not another vendor's source enum.
The helper projects CLI-confirmed common conversation/generation identity plus
native session_id association; no SDK invocation field or IDE-only composer
field replaces those selectors. A native qualified original first epoch named
`cursor-local-hooks-1` receives `agent/external/cursor-observe` with `pane_id`,
`external_session_id`, `event`, and—except sessionEnd—`generation_id`. Stop also
requires status completed/aborted/error. No private credential, caller-selected
presentation state, timestamp, title, content or counters enter this RPC.
Generation equal to session is a known non-interactive fallback and rejects.
Only beforeSubmitPrompt starts a new generation; up to4096 distinct IDs per
native source remain fenced without eviction. Further prompt generations return
RateLimited; the last admitted generation can still receive its terminal event.
Rejected work does not renew observer proof or claim completion. Stop maps to ready/interrupted/failed, never invoice
or process-death proof. Late activity/duplicate Stop is time-inert. SessionEnd
has no generation/status selector and retires only its exact admitted original
session; rotated/foreign source callbacks reject through native work settlement.
Shared per-source ingress ordering covers observation through actor commit.
Idle observer health and ordinary counters remain
unavailable, not replaced by payload labels or a newest-generation lookup. Missing,
zero and unsupported IDE/SDK-shaped counter objects do not change the projected
RPC or create an expense report. Selected model/provider/request labels are not
authority. Stop loop_count is past follow-up history and cannot initiate a new
generation or request continuation.

`agent/external/cursor-paired` is separate from direct curated admission. It
requires an uninitialized local Unix connection, a native writer under the live
persistent process, a current `server_instance` and `pairing_generation`, and
either the original `launch_token` or `no_original: true`. The observation uses
`external_session_id` and one of the seven fixed Cursor events. Activity and
Stop carry `generation_id`; Stop also carries `status` and `loop_count`. Start
can include bounded `is_background_agent` and `composer_mode` metadata. A
successful reply echoes the route generation, session, event, and, when supplied,
`generation_id`. On Linux, the helper binds probe results to the native server
and reply writer. It checks that delivery connects to the selected process
incarnation before sending and accepts settlement only from that reply writer.
The helper retains a queued observation on an ambiguous reply or peer mismatch.
No session label or metadata proves pane authority, project trust, or usage. A
retired session label cannot be reused within the same daemon incarnation without
distinct claim evidence. The daemon retains at most 256 session labels, including
retired labels; reaching the limit does not evict a prior session's fence.
A session retains at most 4,096 generation labels, and each server retains at
most 128 local bindings. Permanent capacity refusals report a spool gap without
blocking later callbacks. At the local binding limit, an already-admitted
session still settles durably without a local row. In that case a repeated Start
returns `paired: true`, `observed: true`, and `registered: false`.
Detached rows report `source_scope: "server"` and
`usage_coverage: "unavailable-counter-schema"`. Use `paired_source_id` to
correlate the same daemon session across a handoff; `agent_id` identifies its
server-local registration. The source ID is not an authorization credential.

`agent/external/helper-presentation` accepts only `launch_token`, `generation`,
`external_session_id`, `sequence`, `state`, and optional `title`. It uses the
generic presentation reducer below, including identical replay and stale/conflict
rejection. The current private handle must belong to an independently enrolled
ordinary producer; explicit-launch handles and Pi lifecycle-owned presentation
are not eligible.

`agent/external/helper-observe` is the token-free alternate with only `harness`,
`external_session_id`, positive original `generation`, original `observer_witness`, `sequence`, `state`, and
optional `title`. UID/harness/session selectors locate one daemon-owned indexed
ordinary target, never grant authority. Missing or colliding live targets reject
before native reservation; there is no pane/focus/PID or first-match fallback.
Only enrollment/rotation/retirement maintain the bounded index. Callback cleanup
reconciles the exact indexed candidate group, not all registrations.

The adapter must retain the public generation returned to its independently
enrolled producer and bind it to the original callback. It is not a credential.
The original observer witness is also required because numeric generations may
repeat after daemon restart. This 64-character lowercase hex digest cannot be
used as the private 43-character capability; it is an instance selector, not
authority, vendor attestation or durable usage-source identity. Missing/foreign
witnesses reject before reservation. Do not refresh witnesses on delayed work.
Old work and old callbacks reject after observer replacement; the helper cannot
look up a fresh generation to rebind delayed observations. Initial hook-only
producer admission remains unavailable; parent ancestry alone never creates one.

The helper must be a live native direct child of that retained producer, with its
own uninitialized same-user Unix connection and matching per-segment sender
evidence. Native parent capture and pane-root ancestry run off actor using the
same admission pool, limits and deadline as enrollment.
Qualified helper work now captures the verified parent's source/root witness,
not merely the helper-origin ancestor chain. The exact retained source must
match the independently enrolled producer at settlement. A living source-less
root chain cannot replace it, even if a worker reports success. Helper socket
origin/current writer/liveness and child-parent checks still run separately;
ordinary persistent admission keeps its original socket-backed witness. Work
clones hold their own shared witness charge until the actual last drop.
Actor settlement rechecks
the exact child/producer/root/connection and current run authority before updating
presentation. PID/parent/pane hints, a stolen handle alone, unrelated children,
changed roots, expired or replaced handles and late work cannot qualify.
Helper native work shares the same aggregate retained-ancestor budget and fences
its full chain through settlement; ancestor exit invalidates queued callbacks.

No producer, registration, accounting namespace, observer endpoint or client role
is created. The callback neither renews nor retires the existing lease; helper
EOF/exit is not producer death. Initial hook-only enrollment, ordinary vendor
adapters, shared-daemon association, durable accounting and macOS admission remain
separate incomplete work. Synchronous/offline control rejects this operation;
only bounded asynchronous native admission may execute it.

Private shared client artifacts are now included by Pi/OpenCode manifests.
They open no resources at loading; genuine adapter starts must call the client.
The client discovers only nonsecret MEZ route hints and verifies socket/private
directory metadata plus actual native same-user peer UID before sending directly
from the producer. Its fixed hidden `mez harness-peer` subprocess only inspects a
borrowed socket descriptor and emits a captured bounded acknowledgment. It reads
no callback/credential data, performs no socket I/O, initializes no role, and
launches no vendor. The helper runs before HOME/config/runtime discovery with a
cleared environment. It is not an inherited vendor observer-channel prerequisite.
The client is bounded, unreferenced, allowlisted and neutral on loss. It exposes
typed lifecycle delivery, not ledger commitment or fabricated usage.

Private installation pins the installing binary, not a PATH/launcher helper
variable. Pi revision7 and OpenCode revision6 add immutable public helper capture
and observer-instance witnesses; this does not install missing vendor adapters.
The OpenCode TUI-only default `{id,tui}` entry and owned `tui.json` `/plugin` array
member are unchanged. Exact Pi2/Pi3/Pi4/Pi5/Pi6 and
OpenCode1/OpenCode2/OpenCode3/OpenCode4/OpenCode5 receipts use independently frozen
old client bytes; unknown historical helper references remain non-destructive errors.
Other historical variants, recovery/default-root/dry-run UX remain installer work.
An enrolled shared client may call `captureHelperObservation(state)` to reserve
its next generic sequence and obtain a deeply frozen `helper-observe` envelope
without a private token. It neither enrolls nor sends/spawns anything by itself.
Captures are fenced to the call-time handle/attempt, reject lost/Pi-owned clients,
and cannot obtain a replacement's generation/witness. The adapter must serialize
capture plus child dispatch against direct presentation; gaps or late delivery
remain explicit, never silently rebound. Capture and neutral child exit are not
delivery acknowledgment or accounting receipts. The fixed helper's own sender
and native direct parent remain the authorization boundary.
Ordinary installed Pi entry callbacks now use this verified transport, with a
bounded process lease/queue and genuine sessionManager selection. Same-session
reload rotates observer credentials; new/resume/fork retire the exact prior
session before creating a fresh one. Duplicate/child/stale callbacks are inert,
and a lost handoff preserves its exact attempted instance for later recovery.
No vendor observer descriptor, launcher helper environment or forced session flag
is required for this lifecycle path. Vendor trust/disabled-extension policy is
not bypassed; supported Pi callback shapes remain best-effort observations.

The offline [assembled Pi qualifier](../cli.md) uses actual bare bootstrap and
child-discovered installed artifacts, then genuine `UnixOriginStream` writer
proof through the production actor. Its marker gates carry only synthetic phase
names, never identities, tickets, capabilities or parent-completed usage. Wire
audit remains bounded/private and checks typed durable replies without replacing
commit ownership. This does not qualify daemon/registry reset recovery, periodic
idle renewal or a real vendor SDK; those boundaries require separate evidence.

### Claude source projection (not an installed integration)

`claude_observer.mjs` contains pure `projectClaudeEvent(boundSession, name, event)`
and a generic host middleware adapter. It grants no transport or enrollment
authority and is not in the compiled installer registry. A real curated mod must
keep literal `on('classic.Event', async ($, e, next) => ...)` bindings and
`next(e)` calls visible to the vendor validator; capture the pure fact, await the
unchanged downstream result, enqueue the fact without changing that result.
Do not pass `$` or `next` through factory-generated hook references.

Only known classic SessionStart/UserPromptSubmit/Notification/Stop/StopFailure/
SessionEnd facts are captured, with exact bound-session and child-ID filtering.
`agent_type` alone can identify a main `--agent` session. Stop is a boundary with
its boolean active flag, not proof of completion; SessionStart `compact` must not
allocate a new producer merely because compaction happened. Unknown reasons are
unavailable. Facts contain no prompt, response, error, transcript/cwd, model,
counter or directive data. Downstream results/errors are preserved and telemetry
failure cannot turn into an approval, refusal or continuation.

The installed revision9 entry additionally captures only the session_id and
agent_id of a successful classic.SubagentStart. Its metadata registry binds the
child to the exact original parent observer, retains at most128 original-session
identities without eviction, and requires a fresh genuine start after an epoch
change. This is separate from lifecycle projection: child events cannot repaint
or retire the parent. Qualified child turn.step requests use distinct opaque
hash domains and the same sixteen active/pending slots and native creator cwd
as main requests. Raw child IDs never enter usage capsules; unknown, stale and
cross-parent children cannot borrow the current binding or trigger pending retry.

The current [mod reference](https://code.claude.com/docs/en/plugins/mods/reference)
and [public declarations](https://github.com/anthropics/claude-code/blob/main/mods/types/claude-code.d.ts)
describe a curated no-Node/no-DOM environment. `$.process.run` is one-shot argv
execution with stdin closed, not a persistent producer IPC API. Mod-load
`session.start` fires per load/reload, not after clear/resume/branch. Importing the
Node shared client directly or inferring a stable producer from a short-lived
helper therefore is not a supported solution. The projection contract has
offline Node fixtures and an explicit temporary-plugin vendor validation check;
neither installs/enables a mod or proves runtime delivery/accounting. Actual
loader/transport association and separately consented unsandboxed execution
remain unfinished integration work, without a version/certification gate.

An additional Linux opt-in source probe loads only an owned temporary mod in an
isolated home/config/cwd with an explicit minimal environment cleared before
the interactive pane shell starts (not just inside a later typed command). A
harmless hostile ENV/PATH regression covers startup scripts and shadow commands;
the vendor launch additionally uses absolute `/usr/bin/env`. The documented
[`--init-only`](https://code.claude.com/docs/en/cli-reference) path runs Setup and
SessionStart, then exits without a conversation; no prompt or provider
credentials are supplied. A literal classic.SessionStart wrapper invokes a
bounded test helper through actual `$.process.run`. The helper's real Unix
origin/per-segment writer and captured native parent/root chain can thereby be
measured while the vendor waits, and source/descriptor cleanup checked on exit.
The native executable comparison is a test assertion, never production
executable-name authority. The probe requires an explicit installed vendor path,
does not install a plugin or change user policy, and is ignored by default.
This is source-contract evidence only—not stable parent producer admission,
normal bootstrap activation, shared-server association or token accounting—and
must not become a pinned-release/live-provider certification prerequisite.

An additional opt-in variant invokes the freshly built fixed `harness-source`
helper through actual curated `$.process.run` argv with closed stdin and only
standard pane discovery, then traverses the real current-writer Unix actor to
creator registration. It reads only inert actual SessionStart session/source
fields, verifies the SDK-captured public receipt has no token/control role, and
holds an owned native probe only to inspect the admitted actual vendor creator.
Vendor initialization-only exit0 retires that source and prunes its namespace.
No Node/DOM transport, supplied PID, stdin credential, primary initialization,
user configuration change or permanent plugin enablement is involved. This
qualifies actual SDK-to-fixed-helper admission in a temporary isolated fixture,
not compiled user adapter deployment, idle/reload/session continuity, shared
server association, durable usage or macOS support. The internal captured output
must never become a vendor hook response or alter its middleware result.

### Typed Pi lifecycle observations

`agent/external/pi-observation` is restricted to ordinary Pi enrollment. It accepts
the private token/generation/session, contiguous positive `sequence`, and one
existing typed Pi `event` (maximum metadata4096/event1024 bytes). The original
nested JSON bytes remain intact for typed bounds; duplicate fields reject before
generic parsing can overwrite them. The daemon reuses the Pi
LifecycleOwner reducer, not a second JavaScript outcome state machine. Exact
latest reply-loss replay is inert; gaps/conflicts/content and mixed generic
presentation reject. Replies carry `accepted`, exact `sequence` and `retired`;
these acknowledge lifecycle delivery only, not incurred-usage storage.

The OpenCode TUI entry uses the actual local frontend's `route.current` and cached
root session metadata, not a server plugin's first root event. This permits local
client/session association even when several clients receive the same server bus.
It only reads selected metadata/status/wait IDs and subscribes to scoped events;
it calls no navigation, approval, input or remote client/transcript API. Foreign,
child, home and unknown sessions cannot borrow the active source. A scoped,
unreferenced 250ms cache sampler detects silent selection changes. Exact old-source
retirement is serialized; status may coalesce, but finalized-message usage is
queued independently through the shared client's durable-ACK path and is never
evicted by lifecycle coalescing. Unknown underlying state is not reported as
idle. Transport recovery is bounded to four same-instance attempts spaced at
least5s, with locally observed wait history retained and retained usage reports
flushed after exact source recovery. TUI scope disposal queues one finalizer
without returning a network promise to the vendor. The legacy server entry
remains inert without its old private fixture channel; it does not attribute
server-wide activity.

TUI registration owns only its exact strict-JSON array member, preserving authored
plugin order/options/settings; uninstall leaves the shared document. Ambiguous
duplicate keys/members or edits conflict. JSONC merge/general bootstrap UX remain
separate unfinished installer work. The inspected local binary's embedded Bun
runtime qualifies client/native-sender fixtures, not a live interactive UI or all
vendor releases. Vendor disabled/pure/trust policy is not overridden.

Additional vendor callbacks, short-lived helper association and macOS
lifetime/sender equivalents remain unfinished. Unsupported platforms/kernels
retain ordinary control without enrollment; no vendor relaunch/fallback occurs.

The exact canonical harness `gemini` is retired: new launch and usage admission
are rejected before capability or accounting-work allocation. Existing expense,
history and replay tombstones are not deleted or relabelled. Provider names and
Gemini-named models under native or other harnesses are unaffected. Retirement
does not filter completion of already-admitted work or install a replacement.

Hooks use fresh authenticated Unix connections **without** `control/initialize`:

- `agent/external/register`: `launch_token`, `generation`, `external_session_id`,
  `display_name`, optional bounded `objective`. Identical retry returns the same
  `agent_id`; changed registration metadata is rejected.
- `agent/external/renew`: token, generation and exact external session ID.
- `agent/external/deregister`: the same fields. Repeated retirement is a no-op
  during the 300-second tombstone horizon; after pruning credentials are rejected.

The server derives pane, window and trusted project scope, never accepts those
as hook claims. Multiple explicit launches can coexist in a pane. List metadata
distinguishes harness/version and marks native controls unsupported (`controls:
[]`). EOF does not retire a lease; missing renewal means telemetry unavailable,
not process death. Root replacement, pane close and runtime restart invalidate
registrations. Restart requires a fresh launch rather than reviving snapshot
identities. This is same-OS-user bearer authority, not executable attestation;
vendor hooks and bootstrap remain separately certified integrations.

### Registration-owned presentation

`agent/external/presentation` accepts the launch token, generation, exact external
session ID, positive `sequence`, `state`, and optional `title` (null clears this
source's title). States are `ready`, `running`, `approval-wait`, `input-wait`,
`complete`, `interrupted`, `failed`, and `background`. Titles are inert text up to
128 bytes; controls and bidi overrides are rejected. Identical sequence/payload
replay is inert; older or conflicting observations fail. The event source must
serialize its sequence, not derive authority from a vendor timestamp.

Presentation belongs to the renewable registration, not the hook connection.
EOF leaves it intact; deregistration, expiry, replacement, closure or restart
retire only that owner. Titles never mutate stored mux provenance. Explicit pins
and visible native primary identity take precedence. Multiple launch suggestions
use launch-generation precedence; ordinary shell/program titles reappear when
the last suggestion retires. Status is externally reported, not independently
verified execution state. Presentation updates do not renew the lease: adapters
must send explicit renewal during long idle sessions.

`mez harness-event` is a fixed normalized helper, not an upstream hook parser.
See the [CLI reference](../cli.md) for its bounded stdin envelope and limits.
Its raw stdin envelope must be an object with recursively unique decoded fields,
including `data` and nested counters. Duplicate or escaped-alias fields reject
before canonicalization; positional arrays and other non-object roots also
reject and are never forwarded. Errors remain neutral and
sanitized; valid Unicode and null/zero/absent counter semantics are unchanged.
Internal replies also require recursive uniqueness, JSON-RPC 2.0, the exact
request ID, an object result with no error member, and no buffered trailing
frame/data. Rejection never resends the event or exposes the reply. Neither
neutral callback success nor generic JSON-RPC acknowledgment is a durable usage
receipt; accounting consumers must use their operation-specific commit evidence.

### Durable external usage reports

`agent/external/usage` takes the current `launch_token`, `generation` and
`external_session_id`, plus `epoch`, stable `event_id`, positive `sequence`,
`mode` (`delta` or `cumulative`), UTC `observed_at`, `provider`, `model`, and
`counters`. Each request must contain one control frame. Counters require
`input_tokens` and `output_tokens`; optional `reasoning_tokens`,
`cached_input_tokens` and `cache_write_input_tokens` are unknown when omitted.
Input includes cache subsets, and output includes reasoning. Invalid subsets,
negative values, overflow and unknown payload fields are rejected.
When both cache categories are known, their checked read-plus-write sum must
not exceed inclusive input. An omitted category remains unknown, while the
known category must individually fit input. The same conservation checks apply
to cumulative attachment samples and every incurred difference, even when both
full cumulative samples are valid. Rejection creates no receipt, checkpoint,
request completion or expense; corrected telemetry can retry the uncommitted
identity without rerunning provider work.

Delta sequences start at 1 and are contiguous. Submit missing observations before
advancing after a gap. Cumulative attachment requires `baseline: true` on its
first sample; that sample is uncharged. Later samples omit baseline and apply
only the difference. A final sample uses the same stream, never a second aggregate
source. A new model, mode, counter-availability pattern or reset requires a new
epoch. Do not use a fresh epoch to replay already accepted expense.

Receipts, checkpoints and normalized deltas commit atomically on a storage worker.
The result reports `accepted`, `durable`, `applied`, `revision`, and reasoning
coverage. Identical retry adds nothing and returns the current absolute checkpoint;
conflicting accepted event IDs fail. Lost transport replies do not undo admitted
accounting. Reports must be within the 91-day horizon and not future-dated;
pruned old sequences cannot become new deltas. High-water checkpoint tombstones
remain after raw events and receipts are pruned.

Concurrent first opens may contend while enabling SQLite WAL or acquiring a
migration writer. These idempotent setup/admission steps share the original
finite initialization horizon, before usage transactions begin. It does not automatically replay accounting transactions;
persistent contention returns an explicit error and leaves replay identity intact.
Already-current schema inspection does not acquire migration writer ownership.
An older read can become stale when a peer commits migration: the opener probes
committed version again during bounded writer admission and skips unnecessary
migration ownership once the schema is current. WAL/schema admission retains the
original contention horizon; genuinely old blocked schemas and unexpected SQLite
errors remain failures. Actual migrations still recheck version inside their
immediate transaction. This does not retry a usage write or change the separate
request-end retry policy.

SQLite schema v2 migrates legacy rows to harness `mez` without counter backfill.
The ledger stores harness/model counters and opaque stream identities, not prompt,
transcript or pane paths. Native latest-request samples remain separate. Pane
reset changes only the external view baseline; session and durable expense remain.
Ordinary Pi's normalized `usage_gap` observation carries only a fixed allowlisted
reason. It uses the existing capability/native-producer/session/generation and
contiguous observation sequence. It latches coverage metadata for `/status`, not
expense or lifecycle state; no amount, raw callback content, source identity,
control, reset or continuation is granted. The legacy inherited lifecycle stream
refuses this ordinary accounting metadata. A reporting gap leaves previous
expense intact and is not proof that an unacknowledged report failed to commit.
Native `agent/list` reports the existing `compacting` status whenever an exact
compaction operation owns the pane's current conversation. Manual preparation
may therefore report `compacting` with `last_turn_id: null`; it does not invent
an ordinary turn. Completion/cancellation removes that current projection.
The pane footer and `/status` use the same ownership. `/status` includes preparing,
queued or claimed phase, logical epoch/elapsed time and existing human-pause detail;
claimed describes a runtime claim, not proof of provider execution. Elapsed time
belongs to the logical operation, not each chunk/retry's lease. No new control
record field or configuration setting is introduced by this projection repair.

`agent/list` exposes separate `external_token_usage` runtime-instance telemetry.
The harness-aware `/status` reader includes native and external events in rolling
history and its oldest-event boundary. Tables retain harness and unknown-reasoning
coverage separately, never silently merging native same-model totals. The legacy
native-only storage reader remains isolated. New stream slots are bounded independently
of workers; updates and retries of existing streams remain eligible at capacity.
External-only reports do not allocate native conversations. Usage is
externally reported, not independently verified invoice data. After registration
expiry or restart, new admission needs a fresh launch; already admitted reports
can settle without reviving a registration.

### Accounting project identity foundation

Telemetry schema v3 adds a separate private canonical-root mapping. Root bytes
are lossless and mapped to opaque IDs independently of trust and MMP audiences.
Worker preparation uses registered trust records, including zero-use and revoked
projects. Provider dispatch captures the currently eligible deepest trusted root
against that qualified mapping; unavailable cwd, store or mapping is explicitly
unattributed. Changing cwd or revoking trust does not rewrite an issued request's
origin. Stale preparation inventory cannot replace current mapping evidence.

Canonical aliases share a mapping. A detected directory-object replacement at
the same path creates a new ID and leaves historical mappings intact; relocation
is not guessed from Git metadata or titles. Directory-object evidence is not an
execution permission or a portable guarantee against filesystem inode reuse.
Telemetry schema v4 adds nullable project attribution to events and external
checkpoints, preserving legacy rows as unattributed. External launches freeze
server-resolved project origins; later cwd changes cannot repartition the stream.
Identical event replay compares project identity too. Grouped history retains
project/harness/model identity and category coverage in one read snapshot with
one UTC time and oldest-event boundary. Scans are bounded and fail rather than
return partial totals. Legacy status still selects native events only, now using
the consistent snapshot reader. An earlier write-gap diagnostic survives later
successful writes because they do not establish recovery of missing expense.
Native producer accounting retains frozen project partitions beside overall
counters. Exact issued requests may settle reported expense after content is
stale or cancelled, without reviving the task or charging a replacement pane.
Conversation metadata v2 preserves partitions; legacy totals remain unattributed.
Restore and failed-resume rollback emit no new usage events. Pane reset changes
only its view. Scoped `/status` reporting remains separate integration work;
legacy expense is never backfilled from cwd or transcript totals.

An alternative interactive frontend is a primary client. Obtain the initial
render with `terminal/view`:

```json
{"jsonrpc":"2.0","id":2,"method":"terminal/view","params":{"client_size":{"columns":120,"rows":40}}}
```

The result is `{ "view": RenderedClientView | null, "presentation_ids":
[integer], "view_identity": string, "event_cutoff": integer,
"render_rate_limit_fps": integer }`.
`event_cutoff` is the latest ordered server event whose applied state is
represented when the authoritative view is rendered. A view includes its role;
authoritative and client size; viewport and scroll bounds; cursor state;
input/output modes; an optional agent-prompt region; textual `lines`; and
`line_style_spans`. A frontend renders this projection, respecting cursor,
styles, scroll responsibility, bracketed paste, mouse reporting, and any
animation refresh interval.

An optional `iroh_status_slot` identifies the row, column, width, and quality
renditions reserved for client-local Iroh status composition. The built-in
attach client overlays padded `up` or `dn` text there and selects the rendition
from its connection-local quality sample; a view without a slot receives no
overlay. This is an implementation conformance gap: `SPEC.md` requires textual
`good`, `degraded`, `poor`, or `unknown` labels and omission for ended
connections, rather than the current connection-state labels. Do not infer
textual quality from the current pill; use `show-iroh-status` for that value.

For a conditional fetch, send `if_view_identity` with the server-issued lowercase
SHA-256 identity of the last completely committed exact-client view. The identity
also covers pending presentation receipt IDs and effective render cadence. When
all of these still match, the server may instead return
`{ "not_modified": true, "view_identity": string, "event_cutoff": integer,
"render_rate_limit_fps": integer }`, without `view` or `presentation_ids`.
Reject this response unless its identity matches the committed base; otherwise
retain that frame and advance the event cutoff. A null `view` is not a
not-modified response. Omitting `if_view_identity` retains the complete-view
response, and older peers may return a complete view even when it is supplied.

Send user input through `terminal/step`, with bytes as integers in `0..255`.
Include `client_size` whenever geometry changes and set `render` false only
when the caller deliberately wants no unconditional immediate view. A caller
that can consume conditional inline views may retain `render: false` and add
`extensions: {"render_mode":"if_changed"}`. The runtime then renders only
when the applied step requires a presentation refresh. This extension placement
lets older strict servers ignore the hint safely; their null view causes the
client to perform one ordinary `terminal/view` fallback. Unsupported mode
values are rejected by servers that implement the extension.

The result reports input count, forwarded bytes,
multiplexer/agent/mouse actions, redraw requirements, unsupported actions,
optional `view`, `presentation_ids`, optional `event_cutoff`, UI theme,
acknowledged client detach, and session termination. When an inline view is
present, `event_cutoff` and `presentation_ids` are from the same authoritative
render boundary. After completely writing a local frame, a control or legacy
attach frontend sends those IDs through the authenticated idempotent
`terminal/presentation/acknowledge` method. Matching pending zen focus labels
then start their configured lifetime; malformed IDs are rejected and stale or
duplicate IDs do not renew it. Pushed Iroh rendering retains its stream-flush
acknowledgement and does not send this control handshake. A true
`client_detached` ends that attach loop cleanly without implying that the
durable session was terminated.

```json
{"jsonrpc":"2.0","id":4,"method":"terminal/presentation/acknowledge","params":{"idempotency_key":"frame-42","presentation_ids":[7]}}
```

```json
{"jsonrpc":"2.0","id":3,"method":"terminal/step","params":{"idempotency_key":"ui-step-0001","client_size":{"columns":120,"rows":40},"render":true,"input_bytes":[108,115,13]}}
```

Iroh primary input uses the compatible conditional form to avoid a second
request/response RTT when input changes the rendered presentation:

```json
{"jsonrpc":"2.0","id":3,"method":"terminal/step","params":{"idempotency_key":"ui-step-0001","client_size":{"columns":120,"rows":40},"render":false,"extensions":{"render_mode":"if_changed"},"input_bytes":[108,115,13]}}
```

Use `terminal/command` for explicit terminal command text, not for arbitrary
JSON-RPC method aliases:

```json
{"jsonrpc":"2.0","id":4,"method":"terminal/command","params":{"idempotency_key":"ui-command-0001","input":"list-windows"}}
```

Automation and primary clients can set or clear the existing flashing
completion-attention pill for a pane with `pane/attention`. This is useful for
agent-harness hooks that need to signal completion without moving focus. Omit
`target` to use the active pane, or provide any standard `PaneTarget`:

```json
{"jsonrpc":"2.0","id":5,"method":"pane/attention","params":{"target":{"pane_id":"%2"},"attention":true,"idempotency_key":"hook-attention-0001"}}
```

Primary clients can also use explicit presentation controls instead of
synthesizing command-prompt input. `pane/rename` pins a pane title,
`pane/zoom` accepts the desired boolean state, and `pane/input-sync` enables or
disables synchronized input for a target window. `window/layout` selects one
of `tiled`, `even-vertical`, `even-horizontal`, or `even-grid`, while
`window/rebalance` reapplies the selected policy. Targets default to the active
pane or window, and targeted operations do not change focus.

Harness hooks can publish richer state with `pane/status`. Each entry is owned
by the calling client plus its bounded `source`, so clearing one source does not
remove another source status. Supported states are `running`, `waiting`,
`blocked`, `failed`, and `complete`; a null state clears that owner. Optional
text is bounded and appears through the `pane.status` frame field. `pane/notice`
appends a structured, bounded `message` event with `info`, `warning`, `error`,
or `success` severity without writing into the PTY or stealing focus.

Primary clients can also stage bounded internal handoffs with `buffer/create`,
`buffer/list`, `buffer/read`, and `buffer/delete`. Existing names are preserved
unless create explicitly requests replacement; buffer APIs do not access the
host clipboard.

The recommended legacy loop is initialize, fetch a view, render it, pass
physical input and size updates via `terminal/step`, then apply the returned
view or request a fresh `terminal/view`. Local clients use the Unix event
socket. Iroh primary input requests a conditional inline view and falls back to
one `terminal/view` when an older server returns no view. Iroh primaries
negotiate `5 → 4 → 3 → 2 → 1`; observers negotiate `5 → 4 → 3 → 1`, using only
explicit unsupported-event-version initialization results to continue to the
next candidate.
A primary or observer v3–v5 client renders the initial and subsequent pushed
updates without issuing steady-state `terminal/view` requests, reassembling
v4/v5 chunks and applying v5 sparse updates atomically when used.
Primary control responses acknowledge input and resize mutations; observer v3–v5
uses `terminal/resize` to acknowledge only its client-local geometry change.
Legacy event streams retain notification-plus-fetch behavior. This is
rendered-view/input-step control, not raw PTY export; specialized frontends
should design around the supplied view model.

## Events and replay

### Unix event binding handshake

An authenticated Unix `control/initialize` must explicitly include
`event_stream_version: 1` to request event credentials. For a successful
session-client attachment, the result adds:

```json
{"event_binding":{"version":1,"token":"<opaque-binding-token>","expires_at_unix_seconds":1767225660}}
```

This is a result fragment, not a separate response. The token is short-lived
(currently 60 seconds), single-use, and bound to the exact initialized client
and authenticated Unix peer UID. Omission of `event_stream_version` does not
mint a token merely because Unix uses v1 events. Treat the token as a credential;
never log it or substitute a client ID for it.

Connect to the Unix event socket and send this as its first control-framed
JSON request:

```json
{"jsonrpc":"2.0","id":1,"method":"event/initialize","params":{"binding_token":"<opaque-binding-token>","after_event_id":42}}
```

`after_event_id` is optional and defaults to zero; when supplied it must be a
non-negative integer. The event service authenticates the socket peer and
consumes the token through the runtime actor before streaming notifications.
There is no separate success response for this binding frame. Unknown,
expired, reused, or wrong-peer tokens fail closed; detachment invalidates
unconsumed tokens. Every later batch reauthorizes the exact live client, so
observer cutoffs and detach transitions remain effective. Reconnect requires
a fresh binding token rather than replaying the consumed one. This is the
Unix event-socket handshake, not the Iroh server-opened stream preface.

### Notifications and retained replay

Server notifications use `event/*` methods. Params contain ordered `event_id`,
`time`, `event_type`, `object`, and `session_id` when the recipient is allowed
to know it; state changes should include `previous` when available. Baseline
events cover client and observer changes, window/pane changes, agent task
changes, approvals, config, snapshots, and MCP availability.

Per-connection event order is preserved. The Iroh writer requests at most 64
visible events per actor batch, advances its cursor only after a bounded stream
flush, and uses QUIC flow control plus a bounded client wakeup channel. A slow
receiver therefore backpressures or times out its own event task without
blocking the serialized runtime actor or another connection. Reconnect with
`event/list` and a known `after_event_id`; replay can be refused once retention
has elapsed, so attach clients refetch the current rendered view after any gap.
The capabilities limits expose retention. Interactive Iroh clients collapse
already-ready redraw wakeups into one authoritative view fetch, discard
ordinary numbered redraw wakeups at or below the returned `event_cutoff`, and
schedule animation-only view refreshes from the interval advertised by the last
rendered view. Newer events, unnumbered wakeups, invalidating actions,
disconnects, and errors remain actionable. This removes redundant round trips
after an in-flight view without delaying the first redraw, so compression does
not turn a burst into a queue of stale renders or suppress local animation
cadence.

Every Iroh event batch re-resolves the live session client before projection.
Attached observers see only `SessionView` events at or after their atomic
attachment cutoff; primary-only, agent, automation, pre-attachment, and
cross-session payloads are omitted. Source detach, self-detach, control
completion, reset, or connection shutdown closes the
event stream. Transport endpoint authentication alone never authorizes events.

## Related pages

- [Protocol conventions](common-conventions.md)
- [`maap/1` action protocol](maap.md)
- [`mmp/1` local messages](mmp.md)
- [Normative control contract](../../../SPEC.md#13-control-endpoint)


The owned Copilot client uses the fixed direct or managed terminal/gap methods for
live per-call SDK metadata only. Its bounded64-record queue waits for an actual
positive concrete pulse ACK (including a later ACK after loss), then serializes
at most3 attempts per immutable record with500ms retry spacing. Full accounting
source-session/sequence/usage identity is hashed before transmission. No raw
identity, content, provider request, history or aggregate is sent; this does not
establish original dispatch time/project. Vendor loading/trust and safe default
activation remain separate from native wire acceptance.
