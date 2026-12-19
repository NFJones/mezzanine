# Cache status and diagnostics

## Purpose

Interpret cache and context diagnostics without mistaking provider reuse for
correctness, authorization, or a privacy guarantee.

## Prerequisites

Use `Ctrl+A :` then `agent-status` from the affected pane's normal shell, or open
its [agent shell](../using-mezzanine/agent-shell.md) and use `/status`.

## Inspect status first

Use `/status` for the active pane's model, policy, roots, context usage, and
token information. Terminal `:agent-status` uses the same view and options without
entering agent mode, allocating a conversation or issuing provider requests.
Plain status is live; scoped/extended status is an acceptance-captured STATIC
snapshot and durable history queries run off actor. Dismissed/replaced terminal
report pagers discard stale completions. At debug or trace logging levels, `/copy-trace-log` exports
the pane's bounded retained diagnostic trace. Review it before sharing: task
and action diagnostics can be sensitive, and trace output is not the audit log.

Use `/status --project` for the invoking pane's eligible accounting project,
or `/status --all-projects` for registered projects (including zero usage),
historical IDs and unattributed remainder. Neither scope accepts a path. These
are STATIC accounting snapshots, while model/context/permission diagnostics
remain pane-scoped. Add `--extended` in either order for off-actor durable history.
All projects share one UTC query instant, consistent read snapshot and visible
1/7/30/60/90-day window set. Missing registry/project/storage is unavailable,
not verified zero. Pane reset does not erase session or durable expense.

All token tables separate Harness, Provider and Model. Native calls are labelled
`mez`; external observations retain their registered harness and category coverage.
Missing reasoning/cache counters are unknown, not zero. External-only status does
not create a native conversation, and external reports never replace native
latest-request/context samples. Pane reset leaves cumulative stream checkpoints,
runtime-instance expense and durable history intact.

Normal Pi sessions report supported finalized assistant-request counters after
one ordinary `mez bootstrap pi` installation. Input includes Pi cache read/write
partitions once; output already includes reasoning. `unavailable-pi-usage-*` in
External Telemetry records a sticky content-free coverage gap (for example,
missing finalized counters/correlation or a lost durable ACK), even after earlier
expense was recorded. It does not erase totals or prove zero/lost expense. Native
request admission, not the callback's earlier cwd/time, freezes project origin.
Pending/deferred and unattributable auxiliary usage are not included; process-local
unsent reports are not a durable cross-process spool. These are supported
observations, never a full invoice or spend-completeness guarantee.

Ordinary OpenCode TUI sessions similarly report completed assistant-message
counters through `agent/external/opencode-observation` after one `mez bootstrap
opencode` installation. The server requires the live enrolled producer,
registered session, durable mapped native source and frozen project attribution;
it filters TUI events by the client-local selected session rather than accepting
server-wide activity, pane hints, message parts,
StepFinish events, costs or transcripts. The shared client uses typed durable
acknowledgments and retains at most 16 normalized pending reports in process
memory for same-report retry/reconnect flush; completion ACKs, lifecycle
coalescing, exact replay and changed finalized payload conflicts follow the
durable source-wide observation ledger. A committed report changes External
Telemetry coverage to `completed-message-external-reported`, never exhaustive
invoice proof. Capacity, outage, restored-process or conflicting observations
remain explicitly unavailable and are not a durable unsent-report spool.
Pi revision13 gives the same healthy observer a finite telemetry-only recovery
window without another finalized vendor callback: initial delivery plus three
shared callback/timer retries, timer offsets250/1000/4000ms and a5000ms monotonic
dispatch horizon. Transport may finish later; frozen report UTC/origin/counters
never change. Failure/teardown cancels future retries, and success does not erase
the sticky epoch gap. Active-plus-pending slots are synchronously bounded at128;
full pending capacity refuses new telemetry instead of evicting incurred reports.
Closed/exhausted unknown-delivery slots remain process-local and can permanently
saturate capacity until process exit, even across reload. This is not a durable
outbox, invoice completeness or cross-process loss-recovery guarantee.
Late readiness/report failures after teardown cannot create new diagnostics in
a successor observer. Existing unfinished-close loss facts captured before
retirement keep their original ordering; an in-flight ACK can settle only its
original obligation, without reviving owner coverage.
An unfinished Pi request is disclosed at a genuine new-run, settled-agent or
session teardown boundary before its observer retires. No amount is charged
without finalized counters, and previous totals remain intact; the retained
last running state is not manufactured into completion merely to disclose loss.

Observer resume selectors and accounting source witnesses are different. A
native-qualified same-live-service resume can restore a fresh transport handle
without changing original request marker, report time, project origin or counters.
Only its exact typed changed-handle reply resets presentation sequence once; an
idempotent receipt or same-handle reconnect does not. Source mismatch still stops
expense reporting. Lifecycle/gap failures remain latched unavailable in the
bounded initial client scope; missing service anchors, source replacement and
cross-process unsent recovery are not fixed by replaying labels or history.

The assembled offline Pi acceptance chain distinguishes admission from expense:
three finalized reports produce three durable expense rows, while a fourth
missing-counter request retains its original readiness marker without a linked
observation or fabricated zero charge. It checks current `/status` and
`:list-agents`, pinned titles and native conversation coexistence, not historical
screenshots. Its source-shaped local process is not real SDK/manual/provider
qualification; idle renewal and combined installed same-live-source
reset/reconnect are separately qualified, not proved by this initial chain.
See the [qualification matrix](../reference-manual/cli.md).

| Observation | Interpretation |
| --- | --- |
| `Cumulative cache hit` | Token-weighted ratio across retained provider samples, including cold starts and auxiliary routing or sizing requests. |
| `Latest request cache hit` | Most recent execution-model request, not the complete turn. |
| `unknown` | The provider did not supply a usable counter; it is not an observed zero. |
| `0.00%` | An observed zero reuse ratio; it is not by itself a continuity defect. |
| `cache_write_input` | Provider-reported cache-write detail. For OpenAI Responses it is a subset of input, not extra tokens to add to the total. |

An accepted compaction replacement clears both context percentage and latest
request cache reuse to `unknown` after the committed canonical head is adopted.
Cumulative token and cache expense stays recorded.
Compactor/router usage and omitted or zero ordinary input usage do not repopulate
these samples; the next positive ordinary execution response does. A failed or
stale completion that never installs a replacement does not clear a newer sample.
Display metadata is checkpointed before the ordinary continuation is admitted.
If checkpointing reports an immediate error, the waiting turn fails rather than
issuing another provider request; cleared in-memory display remains unknown.
With deferred persistence, a later write error retries only the generation-owned
metadata snapshot and does not queue another provider continuation.

Another context rejection of an unchanged accepted head does not generate a
replacement summary or reset lineage again. The reentry fence requires fresh
eligible source or changed relevant input configuration; a new pressure sample
alone is insufficient. An explicit new `/compact` remains available for eligible
history. This fence does not alter cumulative expense or grant MCP/tool rights.

Terminal compaction errors keep the original operation, dispatch, phase, model
invocation count, serial dependency depth and elapsed-time observations for
preparation, manual/worker errors, publication recovery exhaustion, claim expiry
and retry-admission refusal. Missing
source reports unavailable progress and `unknown` counters. Physical retirement
and reported expense settle independently of these diagnostic snapshots.

## Distinguish a cold request from a continuity failure

Compaction, a provider/model switch, or an exceptional recovery can change the
request shape and produce a cold request. A later warm request updates the
latest sample without erasing earlier cold samples from cumulative accounting.
Provider residency, load, and elapsed time can also affect reuse.

Trace classifications such as `new_turn`, `compaction`, `provider_switch`,
`model_switch`, and `append_only` help explain changes. `unexpected_rewrite`
is a local continuity warning, not the provider's cache decision. Preserve that
diagnostic and the preceding change when escalating; repeatedly retrying a task
does not prove or repair cache behavior.

Local `compaction` means a non-append-only rewrite introduced new content from
canonical prefix/selective compaction-summary blocks relative to the previous
snapshot. They retain explicit identity through durable replay and provider
projection; a UUID-shaped ordinary Memory label is not summary evidence.
Known legacy summary labels remain recognized by the same shared classifier.
Keeping, moving, duplicating, or removing an old summary is not a new compaction
transition. Such a rewrite reports `new_turn` at a turn boundary, otherwise
`unexpected_rewrite`; provider/model switches take precedence. A first snapshot
reports `new_turn`, even if it already contains a summary. This classification
does not prove auxiliary compactor dispatch; inspect operation traces separately.

For OpenAI, `Provider wire prefix` compares the ordered input and cache-affecting
request settings actually sent. `input_bytes` is the serialized input size;
`common_bytes` is the identical leading input size. `append_only=true` requires
that prior input remained an exact prefix and the relevant request envelope
was unchanged. This proves local request continuity, not that the provider
stored or reused those bytes.

ChatGPT browser/device diagnostics describe the request after adapter
transformation, including whether cache options survived, byte counts/digests,
requested control categories, and elapsed duration. Header and response
identifiers are represented by presence or digests rather than raw values in
these diagnostic fields. Missing metadata does not prove a routing failure or
cache miss. Do not generalize the redaction of these fields to the entire trace,
which can contain other task diagnostics.

Changes in action-result or MCP-directory bytes explain request growth; they do
not establish permission to call a connector. Forked conversations use distinct
cache routing keys. That separation does not guarantee cache hits, provider
eviction isolation, billing isolation, or a provider-side security boundary.

## Run an optional live OpenAI observation

The ordinary test suite does not call providers. This opt-in probe makes **two
live, potentially billable requests** to the canonical direct OpenAI Responses
API with a synthetic prefix, not project or conversation data. It requires an
API key supplied through the environment and an explicitly selected model.
Run it only on a trusted machine; environment secrets remain accessible to
appropriately privileged local processes. Do not type a real key into shell
history or enable shell tracing.

**Current credential-exposure limit:** the script also passes the authorization
header to `curl` as a command-line argument. The key can therefore be visible
to processes or monitoring tools allowed to inspect that process's arguments,
even though the probe's own output is sanitized. Do not run it on a shared host
or where process-argument collection is enabled without an approved credential
handling policy.

With `OPENAI_API_KEY` already supplied by your approved credential workflow:

```sh
MEZ_OPENAI_CACHE_PROBE=1 \
MEZ_OPENAI_CACHE_PROBE_MODEL=gpt-5.6 \
just probe-openai-prompt-cache
```

Select a model available to your account. The default mode is `implicit`;
`MEZ_OPENAI_CACHE_PROBE_MODE=explicit` is accepted only for a GPT-5.6-or-newer
model that supports explicit breakpoints. Each request has a default 60-second
timeout, configurable with `MEZ_OPENAI_CACHE_PROBE_TIMEOUT_SECONDS`.

The second request retains the first as an exact input prefix. The probe prints
sanitized shape/digest, timing, and usage observations, not the key, prompt, or
output. A zero or missing `cached_tokens` value is an observation, not a test
failure. The probe qualifies only the direct API-key backend; it does not
qualify ChatGPT browser/device caching. Do not substitute browser/device
credentials for an API key.

## Escalate safely

1. Record the provider/backend, model, observed counters, and timing.
2. Note recent compaction, model, project-guidance, or integration changes.
3. Preserve the bounded continuity diagnostic and relevant action result.
4. Review and redact a copy before sharing; never attach raw conversation
   context or credentials merely to explain a cache ratio.

## Objective display-mirror health

The existing async-runtime counts expose `objective_mirror_pending_keys`,
`objective_mirror_tracked_keys`, `objective_mirror_slot_phase`, and bounded
confirmed/busy/failed/refused counters plus a fixed last-failure reason. These
are actor-owned memory observations; querying them does not read the mirror
index or inspect private filesystem paths.

`in_flight` means one optional worker owns physical I/O; `receipt_pending`
means its result still owns the slot until actor collection; `observing` is
short receipt-mutex contention, not evidence that I/O finished. Confirmation
refers only to a current local cache revision, never a transcript append receipt,
turn acceptance, provider lease, or proof of durable user-objective metadata.
Refused/failed counts are not hidden by successful unrelated writes. An identical
explicit objective refresh can retry a failed cache value. Permanently stalled
storage can retain one physical job indefinitely without creating more jobs or
blocking essential persistence and unrelated actor requests.
A physical failure or cancelled optional job is counted once when its receipt is
consumed, even if a newer value or a deletion already superseded it; freshness
gates confirmation, retry, and UI refresh only.

Optional jobs also retain a revocable conversation registration shared by store
clones. Deletion revokes those registrations and prunes under the index write
lock, so a retained pre-delete job cannot recreate a successfully pruned row or
be acknowledged as current. A fresh explicit publication can reuse the same id;
it receives a different registration, never reactivates the old job. At most
4,096 live registrations are retained per shared store handle; `registration`
refusal means bounded capacity, short mutex contention, or unavailable registry
state, not a persisted cache value. Retry an explicit publication after the
admission condition clears. No raw conversation, title or path is reported.

This fence is local to clones of one store handle, not a cross-process deletion
tombstone. Conversation deletion still uses its existing synchronous storage
operations and blocking cache prune; its latency is not covered by the
nonblocking objective-publication guarantee. Cache-prune I/O failure remains
best-effort, as before. No actor-side optional queue drain or worker join is added.

## Related pages

- [Context and continuity](../agent/context-and-continuity.md)
- [Audit and diagnostics](../safety-and-trust/audit-and-diagnostics.md)
- [Troubleshooting](troubleshooting.md)

## Next step

Use [Troubleshooting](troubleshooting.md) when cache status accompanies an
observable execution, provider, or persistence problem.
