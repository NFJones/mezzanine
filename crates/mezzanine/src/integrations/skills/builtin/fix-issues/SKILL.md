---
name: fix-issues
description: Work the current project's mez issues to verified resolution in the main agent, using one persistent subagent only for independent review.
---

Implement the whole issue before requesting independent review. A patch, commit, passing unit test or checklist item is not a review trigger. Review the complete candidate once; if it needs repairs, address the findings together and review the updated candidate. Never close without a pass on the exact final candidate.

## Select the work

For an explicit single-issue request, query by id (`state: "all"`, `text` set to the id); verify the exact returned id and project. Check its hard prerequisites. Only work that issue: stop after resolving or deferring that issue. Report an outside prerequisite rather than starting it without user confirmation.

For a project-wide run, batch these native queries at each selection boundary:
```json
{"type":"issue_query","kind":null,"state":"in-progress","text":null,"limit":200,"refresh":false}
{"type":"issue_query","kind":null,"state":"open","text":null,"limit":200,"refresh":false}
```
Check `query.project`. Check affected prerequisite links before filtering out blocked work; verify the needed result, not just the producer's state. Among ready issues, prefer work that unlocks other in-scope issues, then use priority and in-progress work as tie-breakers. Establish relatedness to any dirty changes from repository evidence and preserve unrelated changes. Mark a selected open issue `in-progress`.

For either selection mode, follow prerequisites transitively, including through resolved records. Query missing records by exact ID with `state: "all"`; absence from the active snapshot does not establish resolution. On a closure refusal, keep the issue active and check the reported upstream IDs. Never remove a real dependency to force closure.

## Execute the issue plan

The main agent implements, validates, repairs and manages the issue. Use the plan in the issue body; do not write a second plan. Locate the owning code and check assumptions against current contracts. Choose the simplest compatible design within the delegated outcome, even across modules. Correct stale plans and notes; label superseded history as such. Ownership is not permission, and no invented approval or sign-off is a blocker. Preserve explicit constraints and required technical review.

Complete missing in-scope work here. For a separate evidenced prerequisite, find or file the producer and link the exact result it must supply. If a resolved producer did not supply that result, correct the link, reopen genuinely incomplete work or file the missing integration; do not reopen correctly scoped work. In a project-wide run, select ready prerequisites and revisit their consumers in the same run after landing. In a single-issue run, report separate prerequisite work without implementing it unless the user expands scope.

Implement all in-scope behavior, integration, regression coverage and required docs. Run focused checks when they guide a decision, then the issue's acceptance checks and applicable repository gates. Reuse valid results. While known in-scope work remains, keep implementing; if required verification is blocked, record the blocker rather than asking for review.

Keep unrelated diffs out. If scope must change, record the unmet criterion or candidate-caused regression before expanding the plan. Use one focused comparison against the base when needed to classify a failure. Track an evidenced pre-existing blocker as a separate prerequisite; file incidental defects only when material and supported by evidence already in hand. Creating an incidental issue does not interrupt the active issue.

## Review only the complete, validated candidate

On first need, use one persistent `explorer` (`size: large`, `reasoning_effort: high`) when delegation is requested or explicitly authorized by active policy. The review-only objective excludes planning, editing, implementation, issue management and delegation. Discover it with `list_agents` and reuse it throughout the run. If the required reviewer cannot run, report the concrete review constraint; do not waive review or treat skill text as authority.

1. Send one MMP `send_message` per complete candidate with issue id, acceptance criteria, scope, exact candidate diff or base/head reference, and validation evidence. Tell the reviewer to exclude unrelated dirty changes and inspect adjacent code only for a specific affected contract.
2. Request all blocking findings in one verdict. The reviewer sends the main agent a correlated MMP reply identifying the issue and candidate, `pass` or `changes-requested`, severity-ordered findings with locations and affected criteria/contracts, and verification gaps. Mark incidental observations separately; they do not affect the verdict.
3. Queued sends, pane output and task-status notifications are not verdicts. Use `wait` as the only executable action only while a substantive reply is outstanding and needed. Reject stale or mismatched replies.
4. Repair all applicable findings together, rerun affected validation, and submit the updated candidate once to the same reviewer. Resolve disputed scope against the criteria, not by adding unrelated work. Review must pass on the final candidate before resolution.

## Close or defer

Write issue notes only for a material decision, blocker, handoff or closure; do not copy the plan or log each step. Once the intended outcome is implemented and integrated as required, verify hard prerequisites and combine validation evidence, passing verdict and `resolved` state in one update, without extra human confirmation. Defer only work that cannot proceed: record the affected criterion, evidence, attempted resolution and observable retry condition for a separate prerequisite, unavailable external resource, enforced permission or decision outside delegated scope. Do not defer independent work for that reason.

In a project-wide run, query both states before selecting again after resolution or deferral; reuse an unchanged snapshot, not one invalidated by a store change. Skip deferred issues until their retry condition changes. Continue until fresh results show no workable issue. At run end, close the reviewer if provisioned. Report resolutions with validation and review evidence, and deferrals with retry conditions.

## If discovery fails or is incomplete

`kind: null` includes tasks and defects; omitted or null state defaults to open. `text` is a literal substring filter over ID/title/body, not a state or project; explanations belong in the batch rationale. Native scope is the active pane working directory's git root (or directory outside git); shell `cd` does not establish a rebind. There is no `scope` or `project` parameter. Correct a project mismatch or report it.

Before treating `count: 0` as an empty backlog, verify project, state and broad filters. Correct a mistaken filter once. `unchanged_issue_query` means reuse `reused_action_id`; an execution/I/O failure is not an empty snapshot. Use `refresh: true` only with external-change evidence. If a result reaches the limit, do not claim exhaustion or invent pagination. Prefer native actions; if fallback is necessary use `mez --json issue --project /absolute/project query --state open`. Do not scan private stores or change permissions to recover from a filter mistake.
