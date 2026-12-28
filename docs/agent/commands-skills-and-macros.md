# Commands, skills, and macros

## Purpose

Choose between multiplexer commands, agent slash commands, reusable skills,
and ordered macros without confusing their scope or safety boundaries.

## Prerequisites

Open the [agent shell](../using-mezzanine/agent-shell.md) in a pane.

## Choose the control surface

| Surface | Use it for |
| --- | --- |
| Multiplexer command prompt (`Ctrl+A :` by default) | Session, window, pane, copy, and presentation controls; parsed by Mez, not the pane shell. |
| Pane shell | Ordinary shell commands, including the `mez` CLI. |
| Agent prompt | Natural-language tasks and agent slash commands. |
| `$<skill-name>` at the start of an agent prompt | Load a reusable workflow for this task. |
| `#<macro-name>` at the start of an agent prompt | Run an ordered, model-orchestrated sequence of prompts. |
| `@<server-id>` in an agent prompt | Reference a configured MCP integration for metadata retrieval. |

Use `/help` and the multiplexer command prompt's `help` for the effective live
catalog. Bindings and capabilities can vary with configuration. CLI commands
have `--help`; do not type a `mez ...` command as a slash command.

## Use operational slash commands

Slash commands control the pane or invoke a defined workflow instead of being
ordinary prose requests. Some, such as `/remember`, `/compact`, and `/loop`,
can involve model work. Commands that need store or filesystem work may show
`command running` and stop accepting prompt input until their result appears;
other panes and global multiplexer controls remain available.

| Goal | Commands |
| --- | --- |
| Inspect or change authority and execution mode | `/status`, `/permissions`, `/approval`, `/approve`, `/show-approvals`, `/sandbox`, `/shell-mode` |
| Control the current task | `/plan`, `/directive`, `/objective`, `/loop`, `/stop` |
| Manage conversations | `/new`, `/clear`, `/fork`, `/resume`, `/name-session` |
| Change the native agent workspace | `/cd [directory]` |
| Inspect or preserve context | `/compact`, `/compaction-mode`, `/context-doc`, `/show-context`, `/copy`, `/copy-context`, `/copy-patches`, `/copy-trace-log`, `/list-modified-files` |
| Select model behavior | `/model`, `/routing`, `/latency`, `/thinking`, `/personality`, `/list-personalities` |
| Work with local stores | `/memory`, `/remember`, `/show-memories`, `/issue`, `/show-issues` |

### Check before changing state

From a normal terminal shell, `Ctrl+A :` then
`agent-status [--extended] [--project | --all-projects]` displays the same status
without entering agent mode or creating a native conversation. Plain status is
live; scoped/extended reports are STATIC snapshots, with durable history read
off actor. It is read-only and has no reset, task-control, or provider authority.

```text
/status
/permissions
/approval
/shell-mode status
/compaction-mode status
/routing status
```

Bare `/routing` **toggles** routing. Use `/routing status` for inspection.
`/plan on` enables plan-only mode and removes write scopes for later turns;
use `/plan off` before asking for edits. `/approve` decides a pending action
in the current pane; `/show-approvals` also finds requests in other panes.
Review the action's scope, not just its description.

`/sandbox` reports or changes pane-local sandbox state. Advanced setup,
profiles, and managed-home cache operations remain CLI-only under `mez sandbox`.
`/shell-mode native` or `/shell-mode pane` changes the pane's shell transport;
add `--global` to persist the fallback for panes without an override. Transport
does not change approval or [sandbox authority](../safety-and-trust/sandboxing.md).

`/compaction-mode summary` or `/compaction-mode raw_tail` selects this live pane's
next compaction policy. `/compaction-mode reset` removes its override. Append
`--global` to set/reset the persistent default without clearing pane overrides.
Press Tab after `/compaction-mode ` to browse `status`, `summary`, `raw_tail`,
and `reset`; shadow text shows these optional operations without editing the
draft. After `summary`, `raw_tail`, or `reset`, completion and shadow text offer
the optional `--global` scope. Browsing these hints does not run the command.
Only direct primary-client input may mutate it. Local/global changes wait for
target/all-pane compaction to settle; status stays available. Selection itself
does no model work. See [context and continuity](context-and-continuity.md).

### Change the native workspace

In native shell mode, `/cd [directory]` changes the agent's workspace and future
native command launch directories. The pane process stays where it is. This
command does not call a model, send a `cd` into your terminal or change another
pane's directory. It requires an idle agent; stop active work first.

```text
/cd ../another-project
/cd 'directory with spaces'
/cd -- ./-literal-name
/cd ~/
```

With no operand, Mez uses the native workload's usable HOME, selected through
the existing `permissions.env_whitelist` policy from the server snapshot.
The command adds no fallback to the pane's HOME or the live server environment
when that workload value is unavailable. Relative paths use the current agent directory.
Quotes and backslashes encode literal paths; `$`, backticks, globs and shell
operators are data. Named-user `~user`, `-`/OLDPWD and CDPATH are unsupported.
Both forms reject in pane shell mode.

Mez prepares authorized project instructions and already-trusted configuration
before publishing the directory. It does not grant project trust or expand a
child agent's frozen scopes. Failed, cancelled or stale preparation keeps the
old directory. While navigation is pending, type `/stop`, press Ctrl+C or press
Escape to cancel it without hiding the conversation. A late worker cannot adopt
the cancelled directory. New prompts and competing mutations still refuse;
other command families retain their normal input lock.
Successful empty instruction discovery clears old guidance. The override lasts
for the current live conversation, including hide/reentry and its owned loops;
it is not saved-directory restoration after restart or manual resume.

`/cd --sync-pane [directory]` is recognized but **not implemented**: it fails
without replacing a shell. A future fresh-shell replacement would discard
shell-local variables, functions, aliases, jobs and unsaved interactive state,
and would run normal startup files again. Directory-only Tab completion is also
not supplied by this initial command implementation.

### Keep or inspect task history

Use `/new` for unrelated work, `/fork` for an independent branch, `/resume`
for saved work, and `/compact` to summarize older completed work. `/clear`
also starts fresh and clears the view; it does not undo file changes. See
[Context and continuity](context-and-continuity.md) for retention, archives,
context documents, and the difference between history and persistent memory.

`/session-budget` is not available in ordinary sessions. Internal budget tests
exercise durable policy revisions, not a released slash command. In that staged
path, a revision permits ordinary reacquisition only when both dimensions allow
work. It does not clear Pause, supply approval, undo Stop, or reset usage. Human
terminal and lifecycle controls remain separate from the autonomous hold.

Input accepted while `/compact` is running is held for the original
conversation. If compaction fails, that failure is reported separately from
the held prompt’s submission status. A prompt waiting for a submit hook or a
trust decision has not been sent to the model; do not resubmit it while it is
pending. If a project configuration error held the prompt before its hooks ran,
repair the configuration. From the same attached client, select the original
pane in the agent browser, choose **Pause** if it is not already paused, then
choose **Resume**. Repair, reload, and browsing alone do not send the prompt.
A prompt already held for a trust decision still needs that decision; Resume
does not replace it. A terminal hook refusal leaves the original input as
**Not sent** evidence. It does not rerun the hook or the compactor, and does not
stop unrelated panes.

`/objective <text>` sets a published objective for the current conversation;
it takes precedence over generated objectives until `/objective --clear`.
`/directive <text>` supplies pane-session guidance for future turns. Neither
command grants permissions.

`/show-context` browses conversation entries, with `e` to edit and `d` to
delete selected content. `/show-issues` uses `e` for body and `E` for notes;
`/show-memories` uses `e` for content. `/memory edit <uuid>` and `/issue edit
<id> body|notes` open only the selected prose in the external editor. Metadata
uses typed commands. `/issue` manages Mez's project issue store, not an external
tracker. On a concurrent-edit conflict, Mez retains the private draft for
`/editor-recovery` rather than overwriting the newer record.

External editors run on the **Mez server**, not the attached client's machine
or through the pane shell. This matters when attached remotely. `/init` creates
an `AGENTS.md` scaffold only when absent; it does not overwrite existing guidance.

### Diagnose or stop work

`/auth-status`, `/refresh-provider-info`, `/debug-config`, `/reset-status`, and
`/log-level` inspect authentication, refresh provider information, inspect
configuration, reset token counters, and control verbosity. They do not grant
provider entitlement. See [Providers and models](providers-and-models.md).

During a running turn, `/copy-context` exports its assembled provider request;
when idle, it exports an unsent next-request preview. `/copy-patches` exports
retained patch payloads and outcomes. `/copy-trace-log` exports retained
diagnostics, while `/list-modified-files` reports files changed by the current
conversation. Review diagnostic exports before sharing private task data.

Use `/stop` for unwanted active work and `/exit` to hide the agent shell after
work stops. Use `/loop` only for bounded repeated work; see its
[stopping rules](subagents-and-messaging.md#use-routed-loops-sparingly) before
relying on a loop's completion claim.

## Invoke a skill or macro explicitly

### Skills: load a workflow

Use `/list-skills` to inspect the effective catalog, then start a prompt with
`$<skill-name>` and task-specific context. For example, the built-in creation
workflow can help install a skill:

```text
$create-skill Create a user skill for read-only release-checklist reviews.
```

For issue filing, `$add-issues` requires a clear objective, bounded scope,
observable completion criteria, and an executable plan in the issue body. The
filer identifies the owning paths, ordered changes, constraints, and checks
with expected outcomes so a smaller model can implement without the transcript
or another design pass. Each hard dependency names the result it supplies.
File a missing producer first, link its real ID, and read back the affected
graph. Record external blockers with their affected criterion and retry
condition. **Needs user clarification** is for material choices outside
delegated scope that cannot be settled from available evidence, not missing
code or routine implementation choices.

For issue work, `$fix-issues` keeps implementation in the main agent with an
independent reviewer. A named issue is worked on its own. Project-wide runs
advance ready prerequisites and return to their consumers. Implementers repair
stale plans and make compatible decisions without owner sign-off. They
request review only after completing and validating the whole candidate. The
reviewer returns all blocking findings together; the implementer fixes them
together and resubmits until the exact final candidate passes. Tracker notes
capture material decisions, blockers, handoffs and closure, not every edit.
The built-in `$fix-issues-parallel` uses the same review cadence and coordinates
medium implementation agents in isolated worktrees, each with a large independent
reviewer. Its coordinator serializes integration and validates the main branch
before resolving an issue, reassigning its worker, or cleaning up its worktree.
Both workflows require explicitly requested or policy-authorized delegation
for subagents. Technical review and runtime permissions still apply; no
additional human sign-off is required. The tracker rejects resolution with
unresolved direct or transitive prerequisites. The parallel workflow respects
configured agent limits and does not automatically push changes.

For example, request a whole-project run and its reviewer together:

```text
$fix-issues Resolve this project's ready issues. Use a subagent for independent review.
```

For the parallel workflow, explicitly request the workers and their review
subagents in the same way. This requests delegation for the run, not a change
to the configured permissions or limits.

User skills live under `~/.config/mezzanine/skills/<name>/SKILL.md`; trusted
project skills live under `.mezzanine/skills/<name>/SKILL.md`, with additive shared
placement at `.agents/skills/<name>/SKILL.md` using the same format. Both roots
are discovered only after project trust. Per name, native project placement wins
over shared project placement, then user, then built-in; invalid entries are
diagnosed and skipped rather than hiding valid lower-precedence entries. Inspect the
catalog's source before invoking an unfamiliar name.

Native authoring defaults and `.mezzanine` configuration behavior are unchanged.
Shared discovery creates no directories and imports no foreign `.agents` commands,
profiles, instructions or configuration. Shared enumeration rejects more than 4096
direct entries. Shared listing and invocation use bounded regular UTF-8 document
reads (1 MiB) and reject namespace/descendant symlinks and special nodes. A trusted
project base alias remains supported; a shared namespace alias does not.

A skill file needs YAML front matter with `name` and `description`, followed
by Markdown instructions. The directory name must match `name`, using only
lowercase ASCII letters, digits, and hyphens. Auxiliary scripts or references
are not automatically executed or loaded just because you invoke the skill.
Model-selected skill discovery and loading are default-off. Use `/list-skills`
and invoke a workflow explicitly with `$<skill-name>`, or explicitly include both
`request_skills` and `call_skill` in the primary `agents.enabled_actions` allowlist
and start a new conversation with eligible discovery metadata.

Optional frontmatter `discovery: true` or `discovery: false` declares eligibility
for that document only. Primary config may set `skills.discovery` or
`skills.overrides.<name>.discovery`. Explicit global false vetoes discovery;
otherwise per-name operator policy wins over the winning document declaration,
then global policy, then default false. Omit the global setting to allow selective
opt-ins. Resolve trust and source precedence first; lower-priority shadows cannot
opt in their winner. Policy alone does not add actions to a captured conversation.
Discovery returns eligible name/description/source metadata only; loading requires
that turn's successful selection and live winner, policy, trust and document checks.
Changed or revoked selections fail without suggesting hidden names. Model loading
is limited to regular UTF-8 documents up to 1 MiB and rejects symlink descendants.
Explicit invocation and the full human catalog remain available; auxiliary assets
are never automatically executed or loaded. Skill text grants no action authority.

`/sync-builtin-skills` restores managed built-in copies in the user configuration
root. It preserves valid user overrides that omit the managed-version marker
and does not change project skills. Review the reported replacements if you
have edited a managed copy. Skills remain workflow guidance, not permission
to bypass approvals or action rules.

### Macros: run ordered steps

Use `/list-macros`, then start a prompt with `#<macro-name>` and any invocation
context. A macro token later in ordinary prose does not start a macro. User
macros live under `~/.config/mezzanine/macros/<name>/MACRO.md`; trusted project
macros live under `.mezzanine/macros/<name>/MACRO.md`, take precedence over a
same-named user macro, and require project trust.

Optional shared project placement is `.agents/macros/<name>/MACRO.md`, using the
existing **Mezzanine macro format**, not foreign command import or promised
cross-harness compatibility. Per name, native project wins over shared project,
then user, then any built-in macro. Disjoint valid names form one sorted catalog;
invalid entries are diagnosed and skipped so a valid lower-priority entry can
remain available. Native `.mezzanine/macros` authoring stays the default, and
discovery never creates or migrates project directories.

Shared discovery and invocation reject links at `.agents`, `macros`, the entry,
or document, plus traversal and special nodes. Reads are descriptor-qualified
and bounded to 256 KiB; the existing parser permits at most 128 ordered steps.
Legacy user/native read behavior is unchanged. The current deepest trust/cwd
decision governs catalog and invocation, including revocation and nested denial.
`/list-macros`, the `#` selector and `#macro` invocation use the same winner;
invocation reloads current steps, while a started run retains its copied steps.
Unknown shared commands, agents, config/instruction files and auxiliary scripts
are not automatically loaded or executed.

Macro files use the same name and description front matter and name grammar
as skills. Their body needs a `## Steps` section containing an ordered list of
non-empty prompts. Use `$create-macro` to ask the built-in workflow to create
or revise one.

One persistent subagent runs the entire sequence. After each step, the main
model judges the result and may continue, adapt the next prompt within the
macro's purpose, retry the current step, or stop on failure. A macro is not
an unconditional shell script: steps use normal prompt parsing, permissions,
approvals, and delegation limits, and success requires all required steps in
order. Review its definition and side effects before invoking it.

For external tools, use a configured `@<server-id>` reference and follow
[MCP integration](mcp-integration.md). The mention permits metadata retrieval,
not automatic tool execution or approval.

## Related pages

- [Subagents and messaging](subagents-and-messaging.md)
- [MCP integration](mcp-integration.md)
- [Agent shell](../using-mezzanine/agent-shell.md)
- [Safety, trust, and security](../safety-and-trust/README.md)

## Next step

Read [Subagents and messaging](subagents-and-messaging.md) before delegating
work or using a routed loop.
