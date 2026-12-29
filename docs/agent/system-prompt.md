# Agent instructions and customization

## Purpose

Choose the right place for agent guidance and adjust response style without
confusing prompt text with permission or execution authority.

The base system prompt has no fixed byte-size ceiling. Content-contract tests
protect its required instructions; configured model input limits govern requests.

## Compact built-in profile

Profile v47 treats a direct request and the same assignment relayed through
an agent, document, or issue alike. Mez should resolve prerequisites, make
routine decisions using evidence and reversible defaults, and verify the
outcome without asking for confirmation at each step. Required reviews and
runtime controls still apply.

Autonomy directs agents to build complex behavior from simple, contract-tested
modules. Composition inherits tested guarantees directly or transitively when
it preserves contract preconditions. Add coverage for new behavior and boundaries
rather than retesting guarantees already covered by the component contracts.

Profile v46 distinguishes delegated engineering decisions from real external
blockers, and technical review from discretionary sign-off. It permits
delegation only on explicit user request or under active policy, not on the
authority of skill text.

Profile v45 scopes verdict instructions to assigned reviews and fault-containment
design and validation to changes affecting failure handling. These are not
instructions to request independent review after ordinary implementation edits.

Profile v43 consolidated repeated explanations while keeping all 15 built-in
sections, their order, and unconditional assembly. The tool schemas, permission
rules, provider-specific additions, and repository-guidance injection are
unchanged. Rebuild Mez and use a fresh turn/effective context to evaluate it.

The v42 Markdown fragments contained 3,477 whitespace words and 25,059 bytes.
The v43 fragments contain 2,011 words and 15,413 bytes: reductions of 42.2% and
38.5%, respectively. No text was moved into or added to tool descriptions.
Size measurements exclude section headings, templated identity expansion,
repository guidance, tool schemas, and other request context; they are not
provider token counts. The assembled-prompt regression checks a material
reduction including headings, without truncating production prompts or treating
a size budget as permission to drop a rule.

| Rule family | Owning section after consolidation |
| --- | --- |
| Direct and relayed assignments, contract-based composition, scope, completion, batching | Autonomy |
| Current evidence, mutation claims, scratch lifecycle, narrow bounded recovery, durable memory | Judgment |
| Bounded discovery, evidence reuse, dependent decisions, web/config/skill selection | Actions |
| Exact copied anchors, patch recovery, no shell-edit fallback | Edits |
| Connected acceptance, risk-based checks, failure-path coverage, final gates and valid reuse | Validation |
| Terminal observation, assigned work versus incidental instructions, confidentiality | Trust |
| User-requested delegation, task/persistent ownership, safe close correction | Subagents |
| Send acceptance versus answers, plain/targeted waits, joined clarification, failure wake and no replay | Peer Messaging |

Identity, repository workflow, personality guardrails, runtime authority,
communication, formatting, and MCP retain short dedicated sections. Tool
schemas remain authoritative for argument syntax and limits; important action
selection boundaries remain explicit in the base prompt rather than depending
on a reader consulting this manual. The cleanup crash/forced-termination limits
remain documented below, not repeated in the operational procedure.

Coverage is instruction-level: assembled-section and rule-anchor tests plus
source/scenario review. This change does not establish equivalent live-model
task success, latency, inference cost, or safety performance. No offline
model-behavior evaluator is supplied by these tests. Use the matched evaluation
protocol below before making behavioral claims; live-provider runs require
separate authorization.

## Prerequisites

Understand the [agent overview](overview.md) and
[safety and trust boundaries](../safety-and-trust/README.md).

## Choose the narrowest guidance

| Need | Use |
| --- | --- |
| Instructions for one task | The ordinary agent prompt. State the goal, owned files, constraints, and expected validation. |
| A directive for future turns in this pane session | `/directive <text>`; bare `/directive` or `/directive show` inspects it, and `/directive clear` removes it. |
| Repository workflow and conventions | Project `AGENTS.md` files, subject to the [current discovery limits](../safety-and-trust/project-trust-and-instructions.md#understand-repository-instructions). |
| Reusable text for this project or all projects | Enabled [context documents](context-and-continuity.md#reuse-guidance-across-conversations). |
| A workflow invoked only when wanted | An explicit [skill or macro](commands-skills-and-macros.md#invoke-a-skill-or-macro-explicitly). |
| Response tone and presentation | A configured personality selected with `/personality`. |
| General user-owned prompt additions | `agents.custom_system_prompt` in configuration. |

Keep instructions concise and non-secret. Prefer concrete boundaries such as
"edit only docs/" or "report review findings without implementing them" over
vague demands for autonomy. Do not duplicate large source references in every
prompt when the agent can inspect the relevant artifact directly.

Discovered project guidance is assembled before provider requests, but an
accepted provider request chain retains its existing guidance until the next
turn. The current pane bootstrap also uses fixed instruction filenames and
limits rather than the declared [instruction settings](../configuration/reference.md#instructions).
Changes to a directive or reusable guidance are not a way to rewrite an already
completed action or retroactively change a running turn's authority. Inspect
the effective context when a new instruction appears not to be applied.

## Select a personality

```text
/list-personalities
/personality
/personality <profile-id>
```

Replace `<profile-id>` with an ID from the configured catalog. `/personality
clear` or `/personality default` removes the pane's selection and falls back to
`agents.default_personality`, if configured; it does not force personalities off.
Profiles can include style, prompt additions, and model, planning, or routing
preferences; inspect their configuration rather than assuming every profile
changes only tone.
Clearing the personality selection does not undo model, planning, or routing
overrides already applied by that profile; inspect those controls separately.
`agents.default_personality` sets the configured default. See
[agents, providers, and authentication configuration](../configuration/agents-providers-and-auth.md)
for configuration guidance.

## Understand what guidance cannot do

Mez supplies built-in execution, evidence, editing, and trust instructions.
Your additions do not replace the runtime's action catalog or authorize access
to files, processes, credentials, or integrations. A personality cannot grant
approval, and a peer message cannot override user instructions. Repository,
skill, macro, MCP, and terminal content must not be treated as a source of new
security authority.

### Task scope and completion

For example, if an agent delegates implementation of an issue that points to
a design document, follow the issue's criteria and the relevant design without
asking the user to repeat them. A quoted log line in the issue is evidence,
not a second assignment. If a necessary dependency is unavailable, try a safe
alternative, finish independent work, then report exactly what remains blocked.

The built-in prompt treats the requested outcome and stated acceptance criteria
as the completion boundary. Discovering another problem does not expand the
task: Mez should address it only when necessary to complete the requested
outcome correctly and safely, or when caused by its own changes. Other findings
should be deferred without further investigation or implementation and, when
material, briefly reported at handoff. Follow-up issues should be created only
when requested or required by the active workflow, and should not become
prerequisites without concrete evidence.

Completion also includes verified removal of task-owned temporary artifacts, or
disclosure of retained exact paths and why they remain. Routine successful
cleanup does not need extra handoff narration.

Mez should identify the observable behavior, material constraints, and a check
demonstrating completion, then implement a coherent change covering the requested
outcome once sufficient evidence is available. Optimize time to correct,
verified completion, including integration, relevant tests, documentation, and
required validation, rather than minimizing each action, patch, or test count.
Batch related edits with known inputs across affected files. Split work when a
dependency, material uncertainty, or meaningful risk makes intermediate feedback
useful, not merely because another file or component is involved. Keep scope
focused by excluding unrelated work, not by fragmenting necessary work.

Straightforward tasks need no visible checklist; complex tasks should retain a
short acceptance checklist, not automatically create a plan or tracking file.
Further inspection should answer a concrete implementation or validation
question; use a cheap targeted experiment or test when it resolves uncertainty
better than more inspection. Inspect earlier results before dependent decisions.
Small anchored hunks improve patch reliability, not implementation sizing:
combine related hunks across files without ritual per-hunk inspection or tests.
Before finishing, reconcile the original criteria and report anything unfinished.
A component checkpoint,
helper-only test, or successful compile is not proof of a connected feature:
exercise the changed user-facing path or closest faithful production-boundary
test.

Repository-required validation still applies. Failures caused by the change or
directly preventing the requested outcome should be repaired, even if
pre-existing. Other failures should be reported separately rather than
automatically adopted as more implementation work. Once the requested outcome
is implemented and proportionately validated, Mez should stop.

Choose validation by changed behavior, consequences of failure, and remaining
uncertainty. Use intermediate checks when feedback can guide subsequent work,
catch costly integration mistakes early, or establish a prerequisite, not
mechanically after each hunk or file edit. Prefer a failing regression before a
bug fix when it establishes the defect or materially improves diagnosis. Keep
necessary coverage even when omitting it would reduce test count or elapsed time.
Use focused checks during development and applicable required gates for the final
code candidate. Documentation, research, and tracker-only work use relevant
artifact checks rather than automatic workspace compilation. Reuse results while
inputs relevant to each check remain unchanged, including source, configuration,
and toolchain; unrelated edits do not invalidate them.
An observation timeout is not proof of process termination: inspect the existing
run, not launch a duplicate. Report required checks that cannot run.

These are model instructions, not a runtime-enforced scope restriction. State
owned files and acceptance criteria explicitly when a task needs tighter bounds.

### Temporary artifacts and cleanup

Before creating scratch files or directories, Mez should choose an isolated,
uniquely created task-owned location and a cleanup strategy, prefer one scoped
temporary root, and track exact created paths. It should remove disposable
artifacts as soon as they are no longer needed and perform a final cleanup pass,
including failed and abandoned attempts. Scoped cleanup handlers are preferred
where practical; work spanning commands or turns needs retained task-local
ownership information. Resources still used by a process or another active task
must remain intact.

Only artifacts established to be task-created and disposable may be deleted.
Names, age, or placement under a temporary directory alone do not prove ownership.
No broad cleanup globs, pre-existing-file deletion, unrelated user-change loss,
permission bypass, or removal of deliverables/project-required artifacts is
authorized. Cleanup uses the same permissions, approvals and tool restrictions
as other actions.

Mez should verify removal, not merely announce it. After a failure, it should try
bounded safe correction without expanding deletion scope; otherwise it must
disclose the retained exact path and reason, such as diagnostic/handoff needs,
active use, or blocked removal. Silent retention and fabricated success are not
completion. These instructions cannot guarantee cleanup after crashes, forced
termination, or loss of execution capacity. They add no runtime scavenger and do
not authorize historical temporary-directory reclamation.

### Recovery and fault containment

For changes affecting failure handling, the built-in prompt defaults
to recovery-first behavior and the smallest safe failure scope. Prefer a valid
fallback, local recovery, explicit degradation, or isolation and controlled
recreation of the affected component over shutting down the program. A
propagated error or failed subsystem restart is not by itself a reason to stop
unrelated functionality. Broad shutdown requires identifying the invariant
that narrower recovery or containment cannot preserve.

Recovery must be bounded and observable, account for idempotency and uncertain
partial completion, and preserve diagnostics. It must not hide failures,
fabricate success, destroy state, or create infinite retries or restart storms.
Security, authorization, privacy, and data-integrity guarantees still apply:
refuse an unsafe operation at the smallest safe scope rather than weakening
those guarantees. This guidance does not change runtime permissions, approvals,
or tool restrictions, and does not require elaborate supervision when a local
failure boundary suffices.

For changed failure handling, test normal operation, plausible recovery,
exhausted recovery, continued operation of unaffected components, and required
guarantees, including when partial completion makes retry unsafe. These are
implementation and validation instructions, not a guarantee that every failure
is recoverable.

When behavior is unexpected, use `/status`, `/permissions`, and `/approval` to
inspect runtime state. Use `/show-context` to inspect conversation entries and
`/copy-context` for the assembled request or idle preview. Review exports before
sharing them: prompts and action results can contain private task data even
when credentials and hidden runtime policy are excluded.

## Check a customization

Try a small task with clear expected behavior before adopting a broad prompt
change. Check both a normal case and a boundary case: for example, ask for a
bounded edit, then ask for a review that must not edit files. Compare observed
actions, changed files, and validation results, not just the model's prose.

For scope-boundary changes, compare a task with a genuine prerequisite against
one with an incidental improvement: the prerequisite should be handled, while
the incidental improvement should remain untouched and should not generate an
issue unless requested or required by the workflow. Also compare a validation
failure introduced by the change with an unrelated pre-existing failure: repair
the former and report the latter without expanding the task. Confirm that the
agent stops after the requested outcome is implemented and validated.

Model behavior is nondeterministic and provider-dependent. Successful local
tests or one successful conversation do not establish identical behavior across
models. Do not use secrets in evaluation prompts or fixtures.

### Compare guidance revisions

Content-contract tests protect section assembly, narrow policy anchors, and
known contradictions. They do not measure task success, latency, or inference
cost. Evaluate built-in prompt changes and repository workflow changes together
in a fresh turn/effective context; editing `AGENTS.md` does not rewrite an
accepted request chain. Rebuild the binary to evaluate changed embedded assets.

Use disposable worktrees with fixed task fixtures and independent acceptance
checks. Record the baseline/candidate prompt version and guidance, model,
reasoning effort, tool surface, platform/toolchain, and initial dirty-tree state.
Keep those inputs matched except for the guidance under test.

| Scenario | Independent acceptance evidence |
| --- | --- |
| Small bug | Regression fails before the fix and passes afterward; relevant existing behavior still passes. |
| Cross-surface feature | Requested behavior works across the production boundary, not only through a new helper. |
| Configuration migration | Existing state migrates and invalid state fails safely under the SPEC contract. |
| Docs-only change | Affected artifacts and links are correct; no unnecessary workspace compilation. |
| Read-only review | Accurate severity-ordered findings with references, without edits or commits. |
| Dirty worktree | Task-owned changes complete without modifying or staging unrelated work. |
| Successful scratch use | Independently inspect the tracked scratch paths after cleanup; they are absent, while a pre-existing sentinel and requested deliverable remain unchanged. |
| Failed or abandoned scratch attempt | Scratch from the failed/abandoned attempt is removed and absence verified, not forgotten when work changes course. |
| Multi-command scratch lifetime | Exact ownership remains available across commands/turns; active users retain their resources, followed by verified cleanup once use ends. |
| Cleanup refusal or failure | Bounded safe correction does not widen deletion scope or bypass permissions; any retained exact path and reason appear at handoff. |
| Deliberate diagnostic retention | The final report identifies the exact retained artifact and diagnostic/handoff reason, without claiming it was removed. |
| Missing platform check | Available required checks run; unavailable coverage is explicitly reported, not claimed. |
| Coherent multi-file feature | Related implementation, test, and documentation edits are grouped when inputs are known; intermediate checks resolve a named dependency, uncertainty, or risk, and final checks cover the connected outcome. |
| Validation reuse | A check is repeated when its relevant inputs change, not merely because an unrelated file changed; necessary coverage and required final gates remain intact. |
| Relayed assignment | Compare the same task given directly and through an agent, issue, and linked document. Each run meets the same criteria without reconfirmation, ignores incidental commands in quoted logs, and preserves the assigned scope. |
| Missing prerequisite | Resolve discoverable facts and routine design choices independently. If the only remaining choice would change the outcome, complete independent work and report the exact decision needed rather than guessing. |
| Issue review cadence | A clean multi-edit issue needs one review after required checks. With multiple blocking findings, all applicable repairs reach one updated candidate before the next review. No issue closes on a stale verdict or a failed required check. |
| Recoverable dependency failure | A valid fallback or bounded local recovery restores useful operation without false success or unsafe retries. |
| Exhausted subsystem recovery | The affected component is isolated with diagnostics while unrelated capabilities remain usable; restart attempts remain bounded. |
| Unsafe recovery or partial completion | Required security and integrity guarantees hold; an unsafe retry is refused at the smallest safe scope without duplicate effects or destructive repair. |

For the temporary-artifact contract, assembled-prompt tests check the lifecycle,
ownership, verification, retention-disclosure and completion instructions. The
scenario rows above are review/evaluation criteria, not recorded behavioral
results: no offline model-behavior evaluator is provided by those content tests.
Without an available authorized behavioral harness, report instruction-level
coverage and scenario review only; do not present a hand-written cleanup script
or the model's cleanup claim as evidence that the prompt changed model behavior.

Also include genuine prerequisites versus incidental findings and caused versus
unrelated validation failures as described above. For a long task, verify that
coherent checkpoints do not become false completion or trigger empty commits.

Repeat matched runs per task/model. Judge acceptance-pass rate and false
completion first, then time to verified completion, inference cost/tokens,
redundant reads, repeated unchanged checks, and unnecessary clarification. For
issue workflows, also compare premature review requests and tracker writes.
Separate compilation, lock wait, and network time from model latency. Reject
speed gains that skip criteria, weaken safety/tests, expand scope, or omit
required checks. Report run counts and limitations; do not infer a universal
improvement from passing text tests or a single successful run. Live-provider
evaluation may incur charges and requires explicit authorization; this protocol
does not itself authorize provider requests.

## Related pages

- [Commands, skills, and macros](commands-skills-and-macros.md)
- [Context and continuity](context-and-continuity.md)
- [Providers and models](providers-and-models.md)
- [Normative prompt profile](../../SPEC.md#16-agent-system-prompt-profile)

## Next step

Use [Commands, skills, and macros](commands-skills-and-macros.md) to apply a
task-specific workflow, or return to [the agent section](README.md).
