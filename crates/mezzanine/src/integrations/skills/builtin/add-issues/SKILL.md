---
name: add-issues
description: Use when recent findings should be turned into mez issue tracker entries.
---

Review all recent findings and relevant evidence available in the current task context before drafting issues. Group related findings into the smallest useful set of issues.

Query the mez issue tracker for obvious duplicates before adding new issues. Group work by independently verifiable outcome, not by file or implementation step. Batch independent filings; separate dependent filings only when they need an id from an earlier result.

Use the local issue-tracker MAAP actions directly when they are available in the current action surface: `issue_add` creates an issue, `issue_query` searches existing issues, `issue_update` refreshes issue metadata such as dependencies, and `issue_delete` removes an issue record.

If issue actions are unavailable, report the missing action rather than negotiating capabilities or guessing shell or MCP substitutes.

## Write the implementation handoff in the issue body

The filer owns the plan. Write for a smaller model that will have the issue and repository, not the conversation. Inspect the relevant owners, existing patterns and tests before filing. Size the plan to the work: a local fix may need only a few sentences, but a ready issue must not leave design or integration to a second planning pass.

- **Outcome and evidence:** Give the observed and intended behavior, source or repro/trigger when known, acceptance criteria, and scope boundaries. Do not invent facts.
- **Implementation plan:** Name the owning paths/symbols and affected contracts. Give ordered changes from entry point through integration, including necessary test and doc changes. State actual constraints and hard prerequisites. Distinguish required behavior from a suggested technique; prefer the simplest compatible repository pattern.
- **Verification:** For each outcome, identify a feasible check and expected result (including relevant failure cases). Name required gates or known verification limits. A smaller model should be able to locate the work, execute it and recognize completion without reconstructing the design.

## Completion readiness

Every filed issue must have a clear objective: one independently verifiable outcome, bounded scope, exclusions and observable acceptance criteria that distinguish completion from partial progress. Make the issue workable to completion by an agent from the issue and checkout alone; do not rely on the original conversation, an untracked plan or a named participant. For investigations, define the expected diagnosis, justified fix or mitigation, and disposition of remaining uncertainty.

Choose the simplest compatible implementation direction from current contracts and evidence. Record material trade-offs and which details the implementer may change. Ownership routes work; do not invent an approval, acknowledgment or sign-off requirement for a delegated engineering decision. Preserve explicit constraints, required technical review and runtime permissions.

For each criterion, account for the inputs: available evidence, work this issue will do, another issue ID and the exact result it supplies, or a concrete external blocker. Include necessary in-project work here or find or file its producer; missing code is not user clarification. If a prerequisite blocks only part of a large issue, separate the independently deliverable outcome instead of blocking it. Do not assume access or replace required external evidence with a local substitute.

You may still file an issue to preserve a concrete finding. Use **Needs user clarification** only for a material outcome or preference outside delegated scope that safe discovery cannot settle. Ask the user specific questions with the affected issue IDs and update the filed issue with the answer. For an unavailable external resource, input or enforced permission, name the criterion it affects, evidence of the blocker and the observable retry condition. In either case record the best-known plan, continue independent work in scope, and do not describe the issue as ready.

When adding an issue, set `kind` to `defect` for bugs or `task` for planned follow-up work. Provide a single-line `title`, use `body` for the supporting details, and set `depends_on` to the issue ids that are hard prerequisites. Use an empty dependency list when there are no prerequisites.

Create prerequisite issues before dependent issues. When a new issue depends on another new issue, add the prerequisite issue first with an empty or already-known `depends_on` list, wait for the returned real issue id, and only then add the dependent issue in a later action batch using that returned id in `depends_on`. Do not invent, predict, or placeholder dependency ids in the same batch. Do not add requirements to issues which cannot be satisfied autonomously on the local machine. Validation against foreign machine types are to be excluded unless specifically requested by the user.

Use `depends_on` only when the consumer needs the producer's completed result, not for preference, overlapping files, review or related work. Read back affected records (including existing consumers of new producers); verify project, real IDs, edge direction, no cycles and a runnable starting point or concrete external blocker for each affected chain. A resolved producer counts only if it delivered the required result. Correct evidenced missing or stale links within scope. If `issue_add` rejects a cyclic or nonexistent dependency, inspect the returned error, verify the reference and retry only with a corrected list. After an ambiguous result, query for a matching issue before retrying to avoid duplicates.
