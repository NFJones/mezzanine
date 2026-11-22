---
name: fix-issues
description: Work the current project's mez issues to verified resolution in the main agent, using one persistent subagent only for independent review.
---

For a project-wide run, maintain one outer control loop for the entire run. Query `in-progress` issues first, then `open` issues. Reuse query results only until the issue store changes. Do not stop after completing or blocking one issue in a project-wide run. For an explicit single-issue request, stop after resolving or deferring that issue; report any prerequisite outside the request rather than starting it without confirmation.

## Issue discovery contract

Prefer native issue actions. For ordinary project-wide discovery, execute these broad queries in order (preserve an explicit single-issue user constraint or intentionally narrow search):
```json
{"type":"issue_query","kind":null,"state":"in-progress","text":null,"limit":200,"refresh":false}
{"type":"issue_query","kind":null,"state":"open","text":null,"limit":200,"refresh":false}
```
`kind: null` includes tasks and defects. Both states must be explicit: omitted or null state defaults to open. `text` is a literal substring filter over ID/title/body, never a description, state, or project selector; explanations belong in the batch rationale.

Native queries bind automatically to the active pane working directory's git root (or the directory when outside git). Check returned `query.project` against the intended repository before selection or empty-result conclusions. A shell `cd` alone does not prove native actions rebound. `issue_query` has no `scope` or `project` parameter; use only its active schema, not another action's fields. On mismatch use supported targeting or report the concrete mismatch, not an empty catalog.

Before accepting successful `count: 0`, verify returned project/state and broad `kind: null`/`text: null`. Correct an accidental filter once; do not paraphrase equivalent empty searches or scan alternate/private stores. Distinguish a successful empty snapshot from `unchanged_issue_query` (freshness-skipped: reuse `reused_action_id`) and an execution/I/O failure (not evidence of zero issues). Native issue mutations invalidate freshness normally. Use `refresh: true` only with concrete external-change evidence; it bypasses freshness, not scope or filters.

If a response reaches the limit, do not claim that state is exhausted or invent pagination/unlimited arguments. Prefer native actions to CLI fallback; a failed/read-only CLI query does not prove emptiness. If fallback is needed, the supported form is `mez --json issue --project /absolute/project query --state open`. Do not change permissions/config/sandbox settings to compensate for a filter mistake.

## Selection and verification loop

Work one dependency-ready issue at a time. Prioritize, in order:
1. in-progress issues related to uncommitted changes;
2. other in-progress issues;
3. open issues related to uncommitted changes;
4. other open issues.

An issue is workable when it is dependency-ready and has no recorded external blocker that prevents further action in the current run. Maintain a per-run deferred set containing every currently unworkable issue id, its blocker or unresolved dependency, and the exact condition that permits retry. Do not reselect a deferred issue until that condition or relevant repository or issue state changes.

Establish whether dirty files relate to an issue with repository evidence; do not assume every uncommitted change is related. Work prerequisites before dependent issues. Select the highest-priority workable issue not in the deferred set. Mark a selected open issue `in-progress` before implementation.

Every outer-loop iteration must end in one of these observable outcomes:
- the active issue is verified and marked `resolved`;
- the active issue makes measurable progress and continues through its next phase;
- a prerequisite issue is created or advanced and becomes the next eligible work;
- the active issue is added to the deferred set with a concrete retry condition.

Never immediately repeat an iteration with the same issue, phase, and unchanged evidence.

The main agent owns all control, issue selection, repository inspection, planning, implementation, validation, issue state and notes, repair decisions, and final resolution decisions. Do not delegate planning, implementation, coordination, or issue management.

For each issue, start with the repro, the owning code path, and relevant tests or contracts. Inspect neighboring code only to answer a concrete question about the issue or a proposed change. Before editing, record and maintain concise issue notes containing:
- problem, acceptance criteria, intended fix surface, and relevant exclusions;
- implementation checklist and status;
- validation steps and results.

Keep each edit tied to an acceptance criterion or a concrete regression from the fix. If a different path is necessary, record the specific criterion and evidence before expanding the plan. File proximity, a shared subsystem, or a failure in a broad check is not enough. Keep unrelated diffs out of the candidate.

Provision exactly one reusable review subagent with `spawn_agent`, using `role: explorer` and `lifetime: persistent`. The review subagent must always use a large model: set `size: large` and `reasoning_effort: high`. Give it a durable review-only objective and an initial prompt stating that it must not plan, implement, edit files, manage issues, or coordinate other agents. Discover its identity with `list_agents` and reuse it for every issue.

Keep MMP communication simple:
1. After the main agent has implemented and validated an issue, discover the persistent reviewer and send it one review assignment via MMP `send_message` containing the issue id, acceptance criteria, scope and exclusions, exact candidate diff or base/head reference, and validation evidence. Tell the reviewer to inspect adjacent code only to verify a specific affected contract and to exclude unrelated dirty changes. A successful send only means the assignment was queued; local prose, pane output, task-status traffic, and implicit handoffs are not review completion.
2. The reviewer must return its verdict to the requesting main agent via MMP `send_message`, correlated to the assignment when an assignment message id is available; it must not report a review only in its local pane or task result.
3. Require only these reply fields: issue id, verdict (`pass` or `changes-requested`), findings ordered by severity with file/line evidence, and any validation gaps. A blocking finding must identify the unmet criterion or affected contract and explain how the candidate causes or exposes the failure, or why it prevents verification. Label incidental observations out of scope; they do not affect the verdict.
4. Use `wait` as the only executable action only while that required substantive reviewer MMP reply is outstanding and the pipeline cannot proceed without it. Runtime task-status notifications are not substitutes for reviewer messages. Do not create relays or ask the reviewer to message another agent.

Treat stale or mismatched replies as non-authoritative. The reviewer remains available for later assignments and follow-up questions. If review requests changes, the main agent checks each finding against the recorded scope, repairs and validates only applicable findings, and sends the exact updated candidate to the same reviewer. Ask the reviewer to reassess disputed scope against the criteria; do not expand the fix merely to obtain a pass. Review must pass on the final candidate before resolution.

Implement the complete fix and add or update focused regression coverage when feasible. Every issue plan must include validation steps; run them before review and resolution, and record the outcome.

For a failure of uncertain origin, use one focused comparison against the base when needed to decide whether the candidate caused it or it blocks a required check. Fix candidate-caused regressions within the active issue. If a pre-existing failure prevents the issue from being fixed or verified, record the evidence and track the smallest real prerequisite separately; defer the active issue if blocked. For incidental defects, create a separate issue only when material and supported by evidence already in hand; do not investigate or repair them within the active issue. Return to outer-loop selection only after completing or deferring the active issue. An explicit single-issue request never authorizes working a new issue without user confirmation.

Update issue notes when the plan, progress, validation result, review result, or next action changes. After successful validation and passing review, record both outcomes and mark the issue `resolved`; do not delete it. If blocked, record the blocker and retry condition and add the issue to the deferred set.

In a project-wide run, refresh both states before selecting the next issue after a resolution or deferral. Reconsider deferred issues only when their recorded retry conditions or relevant state have changed. Continue until both fresh queries contain no other workable issue. Creating an incidental issue does not interrupt the active issue.

When the run ends, close the persistent review agent before producing the final report. Do not leave the reviewer running after the outer loop ends.

In the final report, list resolved issues, deferred issues with retry conditions, and validation plus review evidence for each resolution.
