# `maap/1` agent action protocol reference

## Purpose

Specify Mezzanine Agent Action Protocol version 1 (`maap/1`), the contract by
which a model proposes visible, local, and runtime-mediated work. It is an
agent-to-runtime action protocol, not a frontend API and not the local
agent-message wire protocol. The [MAAP contract in `SPEC.md`](../../../SPEC.md#98-mezzanine-agent-action-protocol)
is normative.

## JSON schema

[MAAP batch JSON schema](maap.schema.json) is a standalone reference for the
default provider-visible action catalog, without optional skills or
session-specific metadata. It preserves the generator's validation keywords
and omits model-facing descriptions. Paste the raw file into LM Studio's
Structured Output schema field to test batch generation.

Mezzanine generates the authoritative schema for each live turn. It can
restrict the action catalog and specialize fields such as `spawn_agent` size
and reasoning effort. The reference schema does not grant permissions or
replace runtime validation.

## Batch envelope and ownership

The model-authored batch is a JSON object containing a non-empty `rationale`
and one or more `actions`. Runtime protocol identity, turn and agent identity,
and terminal-state bookkeeping live on request, execution, audit, and result
records rather than on the model batch. Mezzanine synthesizes stable action
identities from provider order before planning and execution.

`rationale` is a concise immediate-action summary, not private chain of
thought. Every action has a `type` and its payload fields. Models must not
supply runtime identity, terminal flags, action-local rationale, authoritative
effect claims, or self-chosen action IDs.

`objective` is a bounded statement of what the agent is currently working on,
carried on the same batch and published for peer discovery. It is a factual
statement of current work, never a copy of the user prompt, and it is additive
to the batch: provider strict-schema carriers require the field as a string or
`null` when it is unchanged, fenced output may omit it, and a null, missing,
malformed, or out-of-bounds objective publishes nothing, never fails the turn,
and never clears the previously published value.

```json
{"rationale":"Inspect the owner before making a focused change.","objective":null,"actions":[{"type":"shell_command","summary":"Locating the owner module","command":"rg -n 'target_symbol' crates"}]}
```

Structured providers carry one complete batch through their native tool or
schema mechanism. Fallback text uses exactly one `mezzanine-action-json` fenced
JSON block. In both cases the same validation, policy, audit, and result rules
apply. The live provider schema exposes only the current allowed action
surface. An absent action type must not be emitted or emulated. When
`request_capability` is itself exposed, use it to request a coarse action
family; otherwise the current surface is final for that response.
Optional provider progress and validated completion feed one MAAP log
presentation boundary. Effective non-streaming responses and streamed transport
responses without previewable MAAP fragments present the complete validated
batch there, without synthetic partial text. Progress never grants action
authority; its absence cannot suppress authoritative completion.
Deferred components retain accepted source and response ordinals until
successful installation. Pending command, result and outcome components remain
ordering barriers even after their header is visible. A bounded presentation-only
retry cannot replay actions or provider requests; repeated publication failure
is reported rather than acknowledged as missing output.
An already-visible header does not bypass result custody: the original result
and presentation occurrence are retained before immediate installation and
survive a failure unchanged. A later publication attempt cannot replace those
bytes or allocate a new occurrence. Installation acknowledges only that exact
source; it does not itself commit canonical execution or permit action replay.
Multiple command entries at one action ordinal are acknowledged individually
after installation. If a later entry fails before installation, retry retains
that entry and its remaining suffix without reappending an installed prefix.
Equal command text with different accepted entry identities remains distinct;
retries preserve each entry's original occurrence and source/copy attribution.
A settled result whose header is already visible still retains its original
immutable source and entry before immediate append. A failed installation keeps
that tuple for publication-only retry, without a new occurrence or changed body;
only successful installation acknowledges and removes the original source.
This log-source acknowledgment is not execution, canonical-result, or required
audit/hook gate acceptance and never authorizes action replay.
Accepted, queued, installed, and retired are separate publication states. Turn
interruption retires unverified assistant speech while preserving independently
accepted action components. Terminal cleanup transfers a failed display install
to its existing conversation-fenced presentation owner; a bounded idle recovery
can drain that source after execution state is gone. The original entry,
occurrence, semantic copy source, and component acknowledgments survive retries.
Recovery drains accepted components without re-entering an execution outcome
producer, issuing work, or promoting a provisional final response. Joined-child
settlement releases eligible parent logs before dependency reacquisition, and
accepted earlier action rows precede a later correction response. Replacement
intentionally retires old display authority rather than writing into a new view.
Approved external completion retains its actor-issued attempt and original
execution group before consuming worker delivery ownership. Terminal context is
retained before optional result installation; completed-hook/audit failures stay
typed errors, not a reason to resubmit the performed action. Exact duplicate
delivery does not invoke those gates again or count another applied execution.
If required auditing is disabled while a native shell action runs, a refused
post-hook start leaves the original action status and raw result intact. The
hook does not launch and the affected turn cannot continue. Restoring logging
does not rerun the command or the hook.
Retirement handoff witnesses identify exact immutable original-conversation
evidence, not merely a turn or persistence key. Repeating the same owned snapshot
does not enqueue another candidate; changed evidence requires distinct acceptance.
Queued candidate ownership does not certify checked history or durable disk append.

An obsolete provider offer yields to the original native execution or healthy
publication-recovery owner; it is not a reason to fail an unfinished action for
missing archive handoff. If provider failure reporting encounters that ownership,
the original execution and context remain in a bounded turn-local refusal. Late
issued results stay retained, but cannot restart work. A required shared
completion-admission failure still prevents new dispatch; it does not make a
successful exact transcript acknowledgment fail merely because its scheduler
pump cannot start more work. Actual writer or shared-integrity failures remain
distinct, and none of these paths replays actions or provider requests.

## Action catalog

Native `apply_patch` selects the in-process filesystem adapter before shell
lowering and reports `native_runtime`, `sent_to_pane=false`, configured sandbox
intent and actual runtime capability enforcement. Typed filesystem outcomes
retain confirmed endpoints and certainty without invented shell exit/signal or
stdout fields. Native `shell_command` retains `spawned_shell`; pane patches keep
`pane_shell`. The [filesystem contract](../../../SPEC.md#process-free-semantic-adapter-contract-and-migration)
defines exact approval, partial effects and cancellation. Action shapes and
permission ownership remain unchanged.

| Action | Required fields | Contract boundary |
| --- | --- | --- |
| `say` | `status`, `content_type`, `text` | Display-only `progress`, `final`, or `blocked` text. Supported plain-text, Markdown, and diff source may render provisionally while streaming. Field closure and whole-action receipt do not finalize it: exact batch validation and complete current-generation rendering precede permanence; final text following pending runtime-visible work also awaits successful settlement. Commands and patches in text do not execute. |
| `request_capability` | `capability`, `reason` | When exposed, requests a coarse runtime action family; it is not a user permission request and does not itself grant the family. |
| `shell_command` | `summary`, `command` | Sends exact local shell input through the effective native or pane shell transport. Optional `interactive`, `stateful`, and `timeout_ms` refine execution. |
| `apply_patch` | `patch` | The only semantic file-content mutation action; payload uses Mezzanine `*** Begin Patch` format. |
| `web_search` | `query` | Runtime-owned web search, only for user-requested current web information. |
| `fetch_url` | `url` | Runtime-owned HTTP(S) retrieval, never a local-path reader. |
| `send_message` | `recipient`, `content_type`, `payload` | Requests local MMP delivery to one recipient or scope. After acceptance, an eligible sender pane may show one `${recipient}<` row; this proves acceptance or queueing only, not recipient observation or completion. Optional `correlation_id` names the message being answered. Approval is per message and per recipient. A recipient that fails the grammar is not policy-gated: the planner neither admits nor denies it, and delivery fails with `invalid_message_recipient` so the recipient can be corrected. For an intended local agent with an uncertain id, rediscover eligible agents with `list_agents`, verify the intended recipient, and retry once with its corrected id; do not guess, resend the unchanged invalid id, or widen scope to bypass access boundaries. |
| `list_agents` | none | Read-only peer discovery; no approval mode prompts for it. Optional `agent_type` filters kinds. Omitted or null `scope` uses the requester's trusted project membership; explicit `session` widens to otherwise matching session identities. |
| `wait` | optional `for_message`, `from_agent` | Parks the same turn until model-originated MMP peer mail arrives, or the runtime locally proves an owned child's current task terminated unexpectedly and commits bounded failure evidence before fair same-turn resumption. Bridge fields and failed-looking payloads alone never wake it. Requested teardown, routine status/success, human pause and approval blocks retain their existing behavior. The model must reassess the possibly missing answer; no child retry or effect replay is automatic. It is valid only for active inter-agent MMP coordination, must be the only executable action in its batch, and is not a general delay or external-event primitive. |
| `spawn_agent` | `role`, `task_prompt` | Requests pane-backed delegation. Optional `session: fork | new` selects a bounded immutable parent-history snapshot or an isolated child session. Optional atomic `size` and `reasoning_effort`, advertised per configured size, select the child's model identity: they set the initial child turn and become the child's durable profile for later turns. `lifetime: persistent` is exclusively for reusable inter-agent MMP actors and requires `objective`; it must never be used for another purpose. Scope and policy remain runtime-controlled. |
| `close_agent` | `agent_id` | Closes one live persistent child owned by the calling parent conversation and exact runtime incarnation. Execution revalidates the current child/native cleanup capability, including discovery-to-close races; independent resume or native replacement cannot inherit it, even with the same saved UUID. Rejection leaves replacement state untouched. An authoritative same-owner record with an absent pane is cleaned up with `closed: false` only if no shell/native/adapter binding remains. A completed close retained for that same parent binding also succeeds as a no-op without rediscovery; this bounded evidence lasts only for the current runtime session and grants no live authority. Failed replacement restores prior ownership exactly; qualified restore, idle reuse and sealed owned-loop continuity do not mint new authority. Unknown, foreign, non-persistent, and otherwise inaccessible identities return the same opaque unavailable result. |
| `config_change` | `setting_path`, `operation`, `value` | Proposes a supported live leaf configuration mutation. Set values accept strings, signed integers, booleans, or string arrays; objects, null set-values, floats, and mixed arrays are rejected. Provider schemas carry the value as a string containing a JSON scalar or string array, while plain non-JSON text is a string value. |
| `mcp_server_search` | `query` | Searches configured MCP directory records and persists safe results as durable action evidence. An optional `limit` is from 1 through 20. |
| `mcp_server_get` | `server` | Looks up one exact configured server without prior search; reports safe unavailable state or its complete available contract. Retrieval is required before calling tools. |
| `mcp_call` | `server`, `tool`, `arguments` | Invokes one durably retrieved MCP tool with JSON-object arguments after live registry revalidation. |
| `memory_search` | `query` | Searches enabled runtime-owned durable memory; a memory UUID retrieves that record exactly. |
| `memory_store` | `kind`, `keywords`, `content` | Stores safe, durable, non-secret memory; optional priority, scope, and retention apply. |
| `issue_add` | `kind`, `title`, `depends_on` | Creates a local project issue; state, body, and notes are optional. |
| `issue_update` | `id` | Updates an issue with explicit replacement or clear fields. |
| `issue_query` | none | Queries local issues with optional kind, state, text, limit, and refresh filters; omitted or null state means open, while `all` removes state filtering. |
| `issue_delete` | `id` | Deletes a local project issue. |
| `complete` | none | Marks the turn complete when exposed by a compatibility surface. |

### Recovering an unavailable persistent-child close

Refresh `list_agents` with `agent_type: "subagent"` or `"all"`; its default
primary-agent view can omit children. Verify a persistent child owned by the
current parent conversation, then retry once with a verified target. If no such
target is verified, abandon the close and continue useful work or report a
concrete cleanup limitation. Do not repeat an unchanged unavailable close,
guess identifiers, widen scope, bypass ownership through another mechanism, or
claim closure. Discovery is not authority; the executor revalidates ownership.

The opaque `rejected`/`unavailable` action result remains in audit and model
context. It is not necessarily terminal turn failure: the existing stable
failed-action budget (`agents.action_failure_retry_limit`) and sibling safety
gates bound synchronous and asynchronous provider correction. New action IDs
do not reset the budget, and no close or completed sibling action is replayed
automatically. Unsent inactive siblings may be abandoned; active external work
or approval-blocked siblings can prevent correction until settled or cancelled.
Both verified corrected close and changed-course normal completion are valid.
Exhaustion settles the turn as failed. Policy/user denials and cancellation are
not this correction case. Neither are post-dispatch checkpoint failures:
pane removal may already have happened, so they must not be called pre-execution
or no-effect failures. Recovery introduces no new settings or lifecycle authority.

### Project-wide issue discovery

For project-wide issue discovery, query explicit `in-progress` then `open`
states with `kind: null`, `text: null`, `limit: 200`, and `refresh: false`.
Preserve intentional user single-issue constraints. Text is an ID/title/body
substring filter, not query rationale. Native project binding follows the
active pane working directory's git root (or directory outside git); inspect
returned `query.project`, rather than assuming a shell `cd` rebound the action.
There is no native query `scope` or `project` argument. Successful `count: 0`,
`unchanged_issue_query` freshness skips (reuse `reused_action_id`), and execution
failures are distinct outcomes. Native mutations invalidate freshness;
`refresh: true` only bypasses it with external-change evidence, never broadens
filters. A response at the limit does not prove exhaustion; no pagination or
unlimited argument is exposed. Prefer native queries; CLI fallback uses
`mez --json issue --project /absolute/project query --state open`, and CLI
I/O/read-only errors are not empty-result evidence.

`request_skills` and `call_skill` are optional paired actions, absent by default.
Explicit action allowlisting plus eligible live discovery policy is required when
capturing a new conversation. `request_skills` has no arguments and returns only
eligible name/description/source metadata. `call_skill` accepts a generic `name`
and optional `additional_context`; it requires this turn's successful selection
and live policy/trust/winner/document revalidation. Neither grants permissions
or automatically loads auxiliary files. `abort` is controller-owned and must
not appear in provider action schemas. Availability of memory, issue, MCP,
network, and other action types depends on the live turn capability surface.

### Canonical optional fields

The canonical internal contract accepts optional fields that a compact
provider schema may omit from a particular turn:

- `shell_command`: `interactive` and `stateful` default to `false`;
  `timeout_ms` is optional.
- `apply_patch`: `strip` is accepted for compatibility but is unsupported by
  Mezzanine patch payloads and should be omitted.
- `web_search`: optional `domains`, `recency_days`, and `max_results` filters.
- `fetch_url`: optional `format` and `max_bytes` response bounds.
- `send_message`: optional boolean `expect_reply` defaults to false. True reserves bounded request evidence before acceptance and returns its actual `message_id`; tracked-cap rejection sends nothing. Runtime-owned macro steps require false and retain their existing task-result gate. Optional nullable `scope` of `project` or `session`;
  omission or `null` defaults to `project`. Optional `correlation_id` is a
  non-empty correlation id of at most 256 characters; the runtime defaults it
  to the current turn id.
- `wait`: optional nullable `for_message` selects a prior accepted tracked send in this conversation. Optional `from_agent` selects one frozen recipient and is required for fanout; self selection is invalid. Unrelated mail may resume inference without consuming the explicit edge. Matching authenticated replies or exact captured owned-task terminal results can settle it; nonowned retirement yields opaque unavailability only. Context precedes fair wake admission, and neither outcome nor tracking authorizes resending or restarting work.
  After 120 seconds without qualified progress, an explicit tracked wait may
  resume once for the unchanged state with `answer_delayed`. This settles only
  the wait control, not the request, and does not bypass live work or other
  holds. A proven local cycle of explicitly parked tracked waits can instead
  offer one eligible original turn `dependency_cycle` without waiting for that
  deadline. Neither result is a dependency or progress witness. Reassess or
  continue authorized independent work; do not automatically resend or replay.
  See [native request-bound waits](mmp.md#native-request-bound-waits).
- `list_agents`: optional `agent_type` of `primary` (the default), `subagent`,
  `internal`, or `all`; optional nullable `scope` of `project` (the default) or
  `session`.
- `memory_search`: optional `limit`; `memory_store`: optional `priority`,
  `scope`, and `expires_in_days`.
- `mcp_server_search`: optional `limit` from 1 through 20.
- `spawn_agent`: optional `placement`, `cooperation_mode`, `read_scopes`,
  `write_scopes`, `session`, `lifetime`, `objective`, and atomic
  `size`/`reasoning_effort`. `lifetime` is `task` or `persistent`; omission or
  `null` means `task`. Use `persistent` exclusively for a reusable agent that
  will be interacted with over MMP, never for any other circumstance, and
  provide its continuing `objective`. An empty persistent `task_prompt`
  provisions an idle actor whose first turn is a later peer-message turn; a
  non-empty prompt starts an optional initial turn. An explicit
  `size`/`reasoning_effort` pair is valid for both shapes and always becomes the
  child's durable agent-scoped model identity.
  Persistent agents remain discoverable and messageable between turns and are
  owned by the creating parent conversation, not globally. `size` is
  `small`, `medium`, or `large`; both fields are required together, and the
  provider schema lists each configured size profile plus the reasoning efforts
  that size accepts. A valid pair resolves against the inherited auto-sizing
  configuration, applies to the initial child turn, becomes the child's durable
  agent-scoped model profile for later turns, and bypasses automatic routing for
  that initial turn. Later turns of that child keep the requested model and
  reasoning level; because the identity is agent-scoped, subagent- and
  agent-scoped profile overrides still outrank it while pane-, window-, and
  session-scoped profile overrides do not apply to that child until it is
  cleared. Per-turn routing stays the pane's separate configured policy, and
  the generated identity lasts for the runtime session because agent-scoped
  overrides are not restored across a restart. `session: fork` copies the
  bounded parent transcript
  into a distinct child conversation;
  `session: new`, or omission, creates an isolated child conversation. Include
  task-critical facts in `task_prompt` in either mode. Session selection never
  broadens authority; omitted scopes inherit the parent and explicit empty
  arrays deny it.

Treat the live schema as authoritative for what the current turn may submit.
Provider compatibility carriers can be stricter than the canonical internal
contract and do not make hidden fields available.

## Execution and approval

Mezzanine validates the complete batch and active capabilities before evaluating
permission. It independently classifies effects; model-supplied claims do not
grant authority. Actions requiring approval become `blocked` and are presented
to the primary client. Denial, cancellation, timeout, policy prohibition, and
pre-execution failure remain durable results rather than being silently retried.

`shell_command` is shell-backed. Native mode starts a fresh compatible shell
inferred from the validated pane root process; pane mode uses the interactive
pane shell. Its `summary` is visible progress text; the raw command is not part
of the summary. Model-authored commands cannot use heredoc/here-string
redirection or invoke MAAP semantic action names as shell programs. Use
`apply_patch` for ordinary file-content edits and shell commands for inspection,
validation, and non-content filesystem operations.

An `apply_patch` payload begins with `*** Begin Patch` and ends with
`*** End Patch`. It contains add, update (with anchored hunks), delete, or
move-with-update operations. Paths are normally relative to the pane working
directory and cannot traverse with `..`. Patch failures are recoverable
evidence: inspect fresh owner context and submit a smaller anchored patch;
do not claim a mutation succeeded until its result confirms it.

Syntax errors identify the batch position and field, such as `actions[1].patch`.
Correction requests require one complete replacement batch: decoded directives
and hunks have physical newlines, with `*** End Patch` on its own line. Literal
backslash-n text, concatenated directives and appended suffixes are not repairs.
Rejected-batch siblings never execute; earlier completed work is not rolled back
or replayed. Existing bounded correction differs from failed-action hunk feedback.

Failure diagnostics use canonical request/budget facts when available, separating
reserved attempts from calls started, phase exhaustion from interaction limits,
and response-only summary work from action correction. Legacy provenance remains
unknown. A qualified response excerpt may be display-truncated; clipping does
not establish provider cutoff or prove that correction was skipped.
Failure-summary failure cannot reopen exhausted canonical correction through a
second runtime budget. Accepted terminal errors retain their request-bound
recovery facts in diagnostics and the transcript; stale or mismatched owners do
not inherit them. Matching `provider_error` cause copies are displayed once.

The file directives are `*** Add File: PATH`, `*** Update File: PATH`, and
`*** Delete File: PATH`. A move uses `*** Move to: PATH` immediately after an
update directive and still requires an update hunk. There is no
`*** Replace File` directive. Update hunks begin with `@@`, optionally followed
by a distinctive anchor, and prefix each line with a space for exact context,
`-` for removal, or `+` for addition. Copy context and removed lines verbatim
from current file evidence. Add-file content uses only `+` lines.

For example, this is patch text to encode in the action's `patch` string, not
a shell command or a unified diff:

```text
*** Begin Patch
*** Update File: note.txt
@@
 unchanged heading
-old text
+new text
*** End Patch
```

Whole-file replacement uses `*** Update File` with `@@ replace whole file`
and only `+` lines, without old/context lines. `*** End of File` within an
update marks a result without a final newline. Under active, non-bypassed
Bubblewrap, absolute targets may be inside effective configured write scopes;
other execution modes require relative paths. These path checks do not confine
an unsandboxed shell, and a multi-file patch is not an all-or-nothing transaction:
confirmed earlier file changes may remain after a later operation fails.

`web_search` and `fetch_url` execute through the runtime HTTP executor and are
policy/audit controlled. `send_message` lowers to MMP; plain `text/plain` is
normalized to `text/plain; charset=utf-8`. `config_change`, `spawn_agent`, and
MCP actions remain subject to their respective runtime validation and approval
rules.

Search execution uses shared typed request/result contracts and a static
DuckDuckGo adapter over that same HTTP executor. The implicit no-key default is
unchanged: HTTPS HTML GET, ten results by default, fifty maximum, 1MiB retained
HTML, 30s deadline and independently bounded 256KiB final-content context.
Numbered title/link output and complete-clean-anchor progress are retained.
Compatibility `domains` append ordered `site:` terms; `recency_days` is not sent
to DDG and only produces a best-effort warning. Legacy nonblank links remain
permissive, not strict citation validation. Requested zero limits output only;
a valid recognized response reports that no entries were requested, not that
the provider found zero matching sources.

Only a complete, bounded HTTP 200 response with recognized completed result
anchors succeeds. Pending HTTP 202, unrelated/nonresult markup, malformed or
unfinished anchors, and truncation fail with `network_search_unusable_response`.
This code carries safe HTTP/size/truncation/outcome metadata and actionable
guidance, never raw HTML or an inferred CAPTCHA/blocking cause. No genuine
completed-empty DDG shape is currently qualified: even genuinely empty but
unrecognized pages fail honestly rather than fabricate a successful no-results
answer. No automatic retry, provider switch, fallback or challenge solving is
performed. Complete cleaned progress entries are provisional and are removed on
final failure; exact attempt/revision and sibling-correction rules are unchanged.
Unsupported frameset, select, foreign-content and fallback container markup is
rejected for the whole response, even when result-shaped anchors appear outside
it, rather than approximating browser insertion modes.

Future strict contracts are separate: checked HTTP(S) links without userinfo,
explicit snippet/extractive/generated provenance, optional observed dates and
usage (never invented charges), hostname-union/subdomain and checked UTC date
semantics, and complete bounded text/JSON from one normalized result. The future
preset is ten results (or a disclosed lower backend cap), 1MiB transport,
32KiB normal/256KiB hard normalized output, and 30s total. Whole hits may be
dropped to fit; citations and JSON are never sliced. No paid backend selection,
configuration, authentication or wire routing is enabled by these value types.

### Peer messaging and discovery

`list_agents` is read-only and available in every approval mode without a
prompt. Its optional `agent_type` defaults to `primary` and lists primary parent
agents only; `subagent` and `internal` select spawned subagents and
runtime-internal controllers, and `all` selects every kind. Each row carries
`agent_id`, `kind`, `is_self`, `role`, `pane_id`, `window_id`, `capabilities`,
presence `status`, and the peer's published `objective`. Rows include the
requesting agent itself plus otherwise matching identities sharing its non-empty
trusted project membership. Optional `scope` defaults to `project`; explicit
`session` widens the same filters to session identities. Scope selection adds no
authority and never exposes project roots or project-scope identifiers. The
result is bounded to 64 rows with 512 bytes per string, reporting at most 16
capabilities per row. The result reports `truncated: true` when the matching set
is larger, and each row reports its own `truncated: true` when it shortened a
string or omitted capabilities.

`send_message` lowers to MMP delivery. The recipient grammar is `session` or
`group:session`, `agent:<id>`, `pane:<id>`, `window:<id>`, `role:<name>`,
`capability:<name>`, or `group:<name>`; bare `agent-…` ids and `%`/`@` pane and
window ids are accepted compatibility forms. Delivery is one-way: a reply
arrives as injected peer-message context in the recipient's own turn, never as
another action result for the sender.

A native send can remain pending under queue pressure. The actor retains the
original action and releases the provider slot. Do not issue a duplicate. If
pressure persists for 30 seconds, a proven refusal can return `capacity` with
`accepted: false` for a same-turn decision. Inspect earlier results before
choosing independent work or a new authorized message. A successful acceptance
is not a delivery receipt or evidence that the recipient finished its task.

Pending admission shares the 128-source semantic staging bound with at most
4 MiB payload and 1 MiB metadata in aggregate including pressure waiters;
ordinary waiters leave two positions, 32 KiB payload and 8 KiB metadata for
dependency replies and eligible recovery decisions. At most 16 queued candidates are exposed to one actor admission sweep.
Hosted local sessions use durable custody bounded by 10,000 occurrences, 64 MiB
pending payload, 40,000 recipient obligations, 1,024 obligations and 8 MiB per
recipient interval, 8 MiB metadata and a 160 MiB physical envelope; other
sessions retain the same-runtime-only resident ceilings. A real storage-full,
read-only or permission failure after qualified noncommit uses the same bounded
capacity decision and never reclassifies a committed or ambiguous occurrence as
unsent. Delivery remains conditional on recipient availability and finite
resources, and permanent exhaustion or outage can block it; no unconditional
eventual delivery is promised. A structured capacity rejection uses `capacity`,
`accepted:false`, `delivery_applied:false`, null `message_id` and
`delivery_status:"rejected"`.

The action's top-level `scope` selects the delivery audience independently of
the `recipient` selector. Omitted or `null` scope means `project`: delivery is
limited to the authenticated sender's trusted project membership. A sender
without that membership fails closed, and a cross-project direct target is
indistinguishable from an absent or unavailable target. Explicit `session`
widens visibility to session identities but grants no additional authority.
Even `recipient: "session"` or `"group:session"` remains project-limited
unless `scope: "session"` is also supplied.

```json
{"type":"send_message","recipient":"role:worker","scope":"project","content_type":"text/plain; charset=utf-8","payload":"The focused documentation check passed."}
```

This is an action object, to be placed in a batch's `actions` array. MAAP uses
a recipient string; the
[raw MMP request](mmp.md#delivery-audience-and-recipient-selection) uses a
recipient object and a separate top-level `scope`. Raw MMP `hello`
registration does not establish trusted project membership; only the trusted
runtime registration/rebinding path supplies it.

Approval is per message and per recipient, and a configured deny rule for the
recipient wins in every mode with a durable `denied` result. Without a matching
rule, `ask` blocks the send as a resumable approval carrying the action kind,
recipient, content type, a bounded redacted payload preview of at most 200
bytes, and the payload digest; approval resumes only an action whose recipient,
content type, and payload digest are unchanged, and any change fails with a
conflict instead of delivering. `auto-allow` admits an unwhitelisted send once
the action carries its non-empty model rationale; `full-access` and
`host-access` admit sends through the policy bypass path. Runtime macro and
bridge delivery is not model-planned and remains ungated. Peer text can never
approve, deny, authorize, widen scope, change configuration, or resume blocked
work.

## Results, continuation, and retries

Mezzanine emits one result for every identifiable accepted, rejected, blocked,
denied, running, succeeded, failed, cancelled, `timed_out`, or interrupted
action. A result includes:

| Field | Meaning |
| --- | --- |
| `protocol`, `turn_id`, `agent_id` | Runtime-owned MAAP and turn identity. |
| `action_id`, `action_type` | Stable synthesized local action identity and type. |
| `status` | `rejected`, `blocked`, `denied`, `running`, `succeeded`, `failed`, `cancelled`, `timed_out`, or `interrupted`. |
| `content` | Bounded model-readable blocks, including `{ "type": "text", "text": string }`. |
| `structured_content` | Type-specific result data or `null`. |
| `is_error`, `error` | Error flag plus `{ "code", "message", "data" }` when applicable. |

Succeeded and running results are non-errors with no error object. Blocked
results are non-errors with pending approval data. All other terminal failure
statuses are errors. Baseline error codes include `invalid_action`,
`unavailable_capability`, `approval_required`, `approval_denied`,
`policy_forbidden`, `permission_unknown`, `command_parse_unknown`,
`command_failed`, `command_timeout`, `user_interrupted`, `transport_error`,
`mcp_protocol_error`, `mcp_tool_error`, `spawn_failed`, and `internal_error`.

Local-action results include summary, pane-shell transport, dispatched command
where relevant, delivery/approval metadata, and bounded cleaned terminal
observation. The continuation receives a compact projection of that result.
Mezzanine may request a bounded correction for model-correctable failures, but
does not automatically repeat completed shell work, approval denials, user
cancellations, or timeouts.

## Provider integration requirements

Provider adapters must preserve the active action surface and lower any
provider-specific carrier or shim into one canonical MAAP batch before
validation. They must not require model-authored runtime identity fields.
Native structured tool output is preferred; text parsing is a compatibility
path, not an alternative authority boundary. Provider transcript projection
must retain enough action/result evidence for continuation while omitting
secrets, hidden policy, wrapper traffic, and audit-only data.

For compatible Chat Completions, the provider wire-request trace can include
`maap_action_type` on a failed attempt. It describes the selected carrier,
the failing action index when known, and whether `type` was absent, a string,
the wrong kind, or unobservable. A shared decoded value is one observation,
not two independent checks. `absent_in_selected_candidate` means the selected
action object lacked `type`; `lost_before_validation` requires evidence from
both sides of a conversion at the same action position. Otherwise origin is
`unknown`: for example, duplicate JSON fields or ambiguous stream fragments
can leave a validation-side observation without proving what the selected
source contained. `maap_action_type=none` means no shape record was emitted,
not that a missing type was observed. Truncated output does not establish
origin. The shape record excludes rejected text, arbitrary keys and values,
and is not repair input.

## Related pages

- [Agent actions](../agent-actions.md) for the concise user-facing overview
- [`mmp/1` local messages](mmp.md) for `send_message` delivery
- [Protocol conventions](common-conventions.md)
- [Normative MAAP contract](../../../SPEC.md#98-mezzanine-agent-action-protocol)
