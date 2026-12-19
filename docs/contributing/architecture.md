# Workspace architecture

## Purpose

Describe Mezzanine's workspace boundaries so contributors can place changes in
the owning crate and avoid coupling product adapters to reusable domain code.

## Prerequisites

Read the repository [AGENTS.md](../../AGENTS.md) before editing. Consult
[SPEC.md](../../SPEC.md) for normative product behavior rather than treating
this page as a behavioral contract.

## Workspace layers

The Rust 2024 workspace has a product composition root and independently
testable lower crates. No lower crate depends on the product package, including
through dev, build, or target-specific dependencies. `Cargo.toml` is the member
inventory; the ownership map below is not a dependency graph.
Use `scripts/check_workspace_graph.py` to verify declared and resolved edges
against the locked workspace, including inactive target declarations.

| Package | Owns | Boundary |
| --- | --- | --- |
| `mez-core` | Stable identifiers and low-dependency shared contracts | No product policy, I/O, persistence, runtime orchestration, or general utility layer. |
| `mez-terminal` | One-pane terminal parsing, screen state, history, styles, width, mouse, and compatibility profiles | Does not own layouts, clients, agent presentation, or multiplexer policy. |
| `mez-mux` | Sessions, panes, windows, layouts, PTYs, input, copy/readline, command planning, themes, and presentation | Is agent-independent and consumes core and terminal contracts. |
| `mez-agent` | Provider-independent agent harness, MAAP, context, provider shaping, policies, scheduling, and integration ports | Leaves credentials, persistence, transport, process execution, and UI to product adapters. |
| `mez-sqlite` | Shared SQLite lifecycle, durability, and private-file primitives | Does not own any product schema. |
| `mez-snapshot-store` | Manifest and payload codecs, private publication, latest selection, index repair, and checked restore input | Accepts captured values; does not choose roots, capture live state, start shells, or apply a restore. |
| `mez-transcript-store` | Canonical transcript rows, archives, receipts, prompt history, saved-session catalogs, and private repository I/O | Product schedules writes and adopts publication or recovery. |
| `mez-usage-store` | Usage schema, budget and expense transactions, replay and reporting, and storage-proven retry refusal | Product selects accounting origins, budgets and cross-store publication order. |
| `mez-mmp-custody-store` | Schema-3 custody repository, bounded recovery and authenticated-origin qualification | Does not activate recovered endpoints, schedule delivery or adopt ACKs. |
| `mez-context-store` | Persisted context documents and deterministic inclusion rules | Does not choose live agent sessions or admit requests. |
| `mez-presentation` | Shared base compositor, diff cleanup, and detached streaming projection | Product shapes input and owns freshness, replay/resize, installation and presentation receipts. |
| `mez-host-platform` | Native locks, boot-scoped clocks, inhibition leases, executable probe and child-wait mechanics | Product selects state roots, shell, desired power mode and child lifetime. |
| `mez-terminal-host` | Local terminal FD I/O, presentation modes, output cadence and clipboard adapters | Product owns live routing, completed-output proof and client lifetime. |
| `mez-wire`, `mez-control-wire`, `mez-view-wire` | Bounded generic framing and strict JSON; inert control and terminal-view codecs | No authorization, I/O orchestration or receipt adoption. |
| `mez-client` | Negotiated Iroh transport, control exchanges and event decoding | Product chooses endpoints and credentials and owns broker startup, attach grants, reconnect intent and effects. |
| `mez-http`, `mez-inference`, `mez-mcp-transport` | Bounded HTTP, concrete inference wire execution, and MCP HTTP/stdio exchange, respectively | Product owns credentials, policy, admission, usage custody and result adoption. |
| `mez-harness-install`, `mez-harness-claude`, `mez-harness-adapters` | Shared installer transactions, Claude artifacts, and compiled vendor catalog/history, respectively | Product authorizes roots and activation and retains private installation branches. |
| `mez-config`, `mez-settings` | Pure configuration documents and editor/frame/theme settings rules | Product resolves live config paths, admission and effects. |
| `mez-managed-handoff` | Value-only managed-shell handoff lifecycle | Product observes native foreground identity and executes or retires effects. |
| `mezzanine` | The `mez` binary and live product composition | Keeps the session service, actor and supervision together; retains the supported `mezzanine::control_client` framing facade. |

## Product composition

`crates/mezzanine/src/main.rs` is intentionally a thin process boundary: it
creates the Tokio runtime and calls the product CLI. The library root owns
application composition. Product subsystems live under their named directories
(`cli`, `config`, `control`, `host`, `integrations`, `protocol`, `runtime`,
`security`, `storage`, and `ui`) behind focused `mod.rs` facades.

Put reusable terminal, multiplexer, agent-policy, or identifier behavior in the
relevant lower crate. Keep credentials, live admission and supervision, and
cross-store orchestration in the product crate. Storage crates own their format
and I/O invariants, not the authority to select a root or adopt recovered state.

Snapshot callers in the product select the authorized root, checkpoint point,
landing focus, and shell metadata. The snapshot store projects captured values,
publishes payload before manifest, and maintains its derived SQLite index. On
resume it checks the persisted data and returns `SessionRestoreInput`; the
product resolves the shell, constructs the session, and reconciles peer receipts.

Agent context contracts are exported through `mez-agent/src/context/mod.rs`.
Its canonical owner retains private typed stable slots and chronological events;
focused children implement append/rebase, range compaction, legacy history
policy, validation, provider-message storage, request projection, and errors.
There is one context store and one checked candidate-before-commit boundary.
Behavior-grouped tests preserve event identity, causal ownership, trust, and
byte-exact projection contracts. `mez-transcript-store` owns transcript repository
I/O; product code retains scheduling, live state application and receipt adoption.

Interactive prompt admission can acknowledge preparation before a turn exists.
Bounded workers use captured inputs for project-overlay preparation and canonical
history reads. Each worker freshly observes the policy sources and commits its
decision against a revocable claim bound to the original submission. The actor
uses the single-use receipt only while live custody still matches. An overlay
change observed by the history worker refuses that submission rather than
installing new policy or rerunning its submit hooks. An external edit after the
last observation may escape that check; this does not bypass in-process
invalidation. Changing a queued overlay's frozen replay binding cancels its
exact command before a worker starts. Restoring the old binding does not revive
that command. Neither submission feedback nor a worker receipt acknowledges peer
messages or authorizes inference. Those effects require turn admission.

Each preparation claim has its own 30-minute monotonic deadline. Expiry or
actor shutdown retires logical authority, not the permit held by a physical
read. After a shared audit joins, each waiting pane reserves capacity before
claiming its trust read and transfers that slot to its own overlay. The actor
waits for capacity alongside ingress, never inside a request handler.

Warm transcript reads may reuse bounded decoded metadata and rows only after
matching freshly read bytes. The typed tail cache is scoped to the conversation,
replay epoch, and archive cut. A cache hit does not replace receipt, payload,
index, or pending-overlap checks. Oversized tails use the checked streaming
reader, so fewer parser bytes on a warm read does not imply fewer disk bytes.

`context/canonical/epoch/mod.rs` owns the shared replay-epoch foundation.
`ReplayEpochContext` moves an existing `AgentContext`; it does not keep another
mutable model history. The typed head and explicit raw membership refer to that
one canonical chronology. Birth revision, current membership, request-cache
identity and runtime attempt generation have separate meanings. Plans snapshot
the expected parent and exact source, and publication clones, validates and
commits one head with retained tail and append-only arrivals.

Instruction handles are scoped to a local owner allocation and monotonically
allocated task generation. Explicit completion changes retention without
changing text or authorship. Stable system/developer/project/policy slots cannot
be completed by a task handle. Pending execution groups and peer handoffs retain
source until their runtime owners retire them. Execution closure also binds the
exact admitted source frontier and checks native declaration/result pairing;
a later append invalidates an older closure fence. This retention metadata does not
prove native execution, reap, message acknowledgment or durable storage. Typed
historical-instruction state survives checked clones and provider preparation,
but bare block imports cannot infer it. Persisting/restoring that lifecycle and
wiring product triggers require their versioned adapters. The foundation's
explicit omission publication contract is not a user-facing raw-tail option.

Runtime process orchestration remains under `runtime/processes/mod.rs`, with
focused children for adapter ownership, typed input delivery, terminal settings,
conversation-bound screens, transaction retirement, termination, and lifecycle
event payloads. All operate on the existing `RuntimeSessionService` state;
process generations, shell interaction epochs, and exact input leases remain
explicit handoffs rather than independently mutable policy stores.

Iroh transport composition lives under `runtime/iroh/mod.rs`. Focused children
own render fragmentation and flush accounting, connection-local control serving,
task settlement, and privacy-safe diagnostic projections. The listener retains
the endpoint and diagnostic registry; successful delivery remains the boundary
for committing render bases and presentation receipts. Transport authorization
and exact-client cleanup stay above the agent-independent presentation crates.

Agent terminal presentation application lives under
`runtime/render/presentation/buffer_apply/`. Its components distinguish cumulative
provider source, immutable worker projection, freshness acceptance, validated
settlement, message acceptance, durable replay/resize, and shell-preview layers.
They all operate on the runtime service's existing conversation screen and
presentation state, not independently mutable stores. Captured response identity,
source revision, geometry, policy, and installed-screen lineage remain explicit
handoffs; a provisional display row is not evidence of action execution.

Optional display caches such as the published agent objective use a separate
nonessential ownership boundary. `runtime/persistence/objective_mirrors.rs`
keeps the actor-side coalescing queue of bounded newest values, revision
tokens, clone-local deletion fences, and content-free status;
`crates/mez-transcript-store/src/store/mod.rs` owns unchanged suppression, recovery, atomic
write, and finite nonblocking lock admission; and
`host/async_runtime/side_effects.rs` polls the lane from the existing
persistence service without awaiting it inside essential settlement. At most one
detached blocking job owns physical I/O, and its unconsumed exact receipt keeps
that slot until the actor collects it, so a dropped task handle never releases
capacity or lets a stale result confirm newer work. Selector and browser refresh
remain actor-owned acknowledgements rather than worker-side state mutation. See
`SPEC.md` and `docs/operations/cache-status-and-diagnostics.md` for the
normative behavior and its explicit scope limits: the deletion fence is local to
clones of one store handle, conversation deletion and cache pruning keep their
preexisting synchronous latency, and filesystem latency itself is never
described as bounded.

### Request-side effect custody

Actor requests share the fitting committed-source transfer used by accepted
completion paths. Capacity is checked before extraction: transient input,
resize, hook, clipboard and status dispatches retain their original service
owners until they fit. Durable writes transfer independently; actual append
receipts still gate producer replies, including appends recovered during a
later lane drain. A consumed pressure refusal is not permission to repeat the
request. Empty service transfers remain usable under unrelated queue pressure,
and newly produced transition effects retain strict admission.

Divider debounce intent is also source-owned. The actor admits each complete
old-timer cancellation/new-generation schedule before retiring its exact client
intent. The bounded refill quantum and existing finite committed reserve apply;
no recovery queue, capacity inflation or input replay is introduced. Real drain
progress retries retained sources without replacing the mandatory drained batch
with an optional refill failure.

### Canonical message sources and payload access

MMP replay, pending delivery and acceptance receipts share one canonical
occurrence. The receipt owns its mutable delivery status, not another payload
reference. Restoring schema9 reconstructs the same sharing relationship.
Payload-free immutable metadata supports routing, original TTL, recipient
indexes, sender provenance and logical byte accounting. Access to complete
envelopes explicitly acquires an existing resident allocation and never reads
storage. Weak tracking lets that acquisition reuse an external delivery or
worker pin after the cache releases its own pin.

Missing bytes stop an eligible recipient prefix; they do not authorize delivery
of a later message. Other recipients can continue through fair fanout. Complete
snapshot capture is fallible: unavailable source bytes fail capture rather than
silently omit pending mail, erase receipts or replace content. Host checkpoints,
snapshot control and startup rollback propagate that failure. Production cache
eviction remains outside normal actor traffic. Trusted callers may release a
cache pin only after positive adoption from the original live storage root.
That adoption retains a fingerprint of the exact immutable source; memory-only
and snapshot-restored rows cannot acquire it from labels or saved text.

The root's reload operation shares its acceptance/ACK connection and blocking
worker lane. It verifies complete stored framing, the original fingerprint,
frozen recipient intervals, audience, sender interval and TTL basis before
publication. A joined result owns private decoded bytes until the original
service adopts them; that result cannot be reissued while its allocation is
still alive. Observer cancellation leaves the actual handle owned. Lost results
retry only after an exact join and paced backoff; obsolete reads discard bytes
without reconstructing mail. Resident-only ACKs protect their hashing sources;
storage-scoped ACKs use original adoption-bound fingerprints for cold prefixes.

A fresh original store can explicitly enable the internal storage policy before
any admission. Its weak allocation ledger charges external delivery pins and
unpublished output independently of canonical indexes; unbound decoder escrow
survives lost workers until actual joined recovery. Logical custody uses separate
storage-scale ceilings while all live/reserved canonical payloads retain the
1 MiB/1,000-entry cache ceiling. Metadata includes worker/cache/reader headroom.
The actor retains at most 64 demand continuations/64 KiB, with exact registration
tokens, original clock plus elapsed time, and replies. Publication constructs the
requesting batch before other consumers run, so a competing load cannot evict
it first. Cancelled queued reads issue no I/O; active cancellation still joins.
No greedy prefetch scan runs. Hosted local session startup qualifies cold restart recovery for its durable
assignment; existing stores or snapshots cannot enable this fresh-store policy
by supplying public identity labels.

Native source schema2 freezes application attribution alongside the canonical
lower source before storage. The runtime derives it from actual shell/layout
ownership and an exact MMP registration; an opaque shell incarnation distinguishes
independent bindings while clone-based rollback preserves the original. A full
SHA256 over the registration's private namespace, shell incarnation and original
conversation makes exact rollback reproducible without a growing history map.
Only descriptive conversation/incarnation fields enter storage; runtime tokens
and reconnect credentials do not. Generic source decoding grants no live binding.
Native refresh runs before source freeze and context selection; ephemeral children
suspend their original parent's delivery. Generic schema9 snapshots refuse the
new source metadata rather than silently lose it. Hosted local assignments supply trusted native checkpoint and canonical
commit/transport recovery; non-hosted modes remain same-runtime-only.

## Ownership and tests

Follow the closest owner rather than forwarding contracts through
`crates/mezzanine/src/lib.rs`. Keep behavior-specific product tests in a
named `tests/` module under the owning subsystem. Shared fixtures must serve at
least two test owners; leave one-consumer setup beside its tests.

New or substantially changed modules need a module-level comment covering
their purpose, boundaries, and key invariants. Public and private Rust items
need rustdoc that describes their behavior, inputs, outputs, and error
conditions. Preserve the workspace's focused-module organization instead of
expanding `main.rs` or creating catch-all files.

## Related pages

- [Development and validation](development-and-validation.md)
- [AGENTS.md](../../AGENTS.md)
- [Manual home](../README.md)

## Next step

Use [Development and validation](development-and-validation.md) to make and
verify a change in the appropriate owner.
