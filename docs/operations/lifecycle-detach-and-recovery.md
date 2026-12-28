# Lifecycle, detach, and recovery

## Purpose

Operate live sessions safely through detach, reattach, snapshots, and recovery
without treating persisted layout data as a resurrection of old processes.

## Prerequisites

Know the basic session commands in [Sessions and panes](../using-mezzanine/sessions-and-panes.md).

## Manage a live session

Use `mez new` to create a session. Bare `mez` attaches to the first session
that accepts a primary client and creates a session only when none is
available. Use `mez list` to discover resumable sessions and `mez attach` to
select one. Press `Ctrl+A d` inside an interactive attachment to leave that
client. For administration from another process, use `mez detach --client-id
ID`; a bare one-shot `mez detach` cannot identify a separate attached client.
Detaching normally leaves pane processes and agent tasks running.

Explicit pane termination requests graceful shutdown and then escalates.
Preserve termination errors and inspect remaining processes rather than
assuming a failed stop completed. Detach is not termination.

A session allows up to 16 equal-authority attached
primaries with independent navigation and transient presentation. One layout
owner controls canonical PTY geometry; non-owner resizes affect only that
client's viewport. Owner detach elects the oldest remaining primary, while
final-primary detach retains canonical size and lets background work continue.

Use `mez serve` to run a foreground session service without attaching a primary
terminal. Select a specific service with `-S <socket-path>` or `-L <name>`, and
use `--json` for scriptable output. A background daemon started by `mez new`
retains stderr and panic diagnostics beside its control socket in a private
`<control-socket>.diagnostics.log`; a foreground `mez serve` reports directly
to its invoking terminal.

Malformed or oversized local MMP frames and ordinary message-socket transport
failures close only that peer. They do not stop the session, actor, listener or
existing pane processes; a new explicit connection can use the released slot.
Raw hello identities/subscriptions are cleaned up on disconnect or cancellation,
without deleting shared mail or independent pane registrations. No messaging
effect is replayed. Bounded diagnostics contain only failure category/count.
Actor/audit/shared-state failures, listener accept errors and connection task
JoinErrors remain critical; inspect those failures rather than treating all
message-service errors as safely isolated.
Final actor shutdown cleans all remaining exact raw socket leases, not every
pane-less identity. An integrity error remains a failed runtime completion even
though owned panes are still terminated; the initiating supervisor failure, if
any, retains precedence over later shutdown errors.
Fresh raw sender evidence is retained only while its authored mail remains.
Snapshot schema4 preserves exact sent objective versions and rejects forged or
unreferenced versions; schemas1–3 cannot adopt that data. This does not relax
active/reusable-owner validation or change shared mail and acceptance receipts.

Raw MMP retirement can remove an idle non-sender without leaving a sender floor.
Recovery still reserves any direct-recipient ID referenced by retained mail, so
a fresh generated owner cannot inherit another recipient's historical mail.
This reservation follows existing retained envelopes; it does not revive the
old connection, subscription, registration, or an extra identity history.

For an explicitly paired remote session, use `mez --iroh-profile PROFILE
attach`, pair without attaching with `mez remote pair --invite-file PATH --name
NAME`, or first pair and attach with `mez --iroh-invite-file PATH --save-as NAME
attach`. Bare remote attach reconnects to the existing host default, creating
one only when none exists; use `new` when a fresh remote session is intentional.
Add `--observer` to attach immediately with read-only access. These selectors
do not inspect the local session registry and never fall back to a Unix socket.
Observer attachment requires an attached layout-owner primary; if none exists,
initialization fails before allocating an observer or changing session state.
A role ceiling of `observer` cannot be elevated to primary attachment. Remote
attach also negotiates an authorized event stream for redraw wakeups. An
observer follows that exact source primary and receives session-view events
only from its atomic attachment cutoff onward. Detaching the source primary,
revocation, self-detach, or stream failure terminates the remote observer and
requires an explicit reconnect. The configured Iroh setup timeout bounds both
event-stream setup and transport shutdown. Use `:exit` only when session
termination is intended; it is not a detach command. A lost termination response
can leave the outcome uncertain, so inspect session state through local control
before repeating it.

Remote terminal input is not retried after an ambiguous connection failure. If
Mez reports that an input outcome is unknown, treat the command as possibly
applied, inspect the session through a new explicit attach, and do not assume
that the lost input is safe to repeat. Ordinary remote connection failure leaves
local Unix administration available. A supervised Iroh listener failure can stop
the host and its Unix listener together; restore the host before local recovery.
See [Persistent multi-session host](persistent-host.md#stop-upgrade-and-recover).

## Snapshot and resume deliberately

Use `save-layout --name NAME` in the command prompt to save live layout state
and `load-layout --name NAME` to replace the current session's layout. Loading
is not a harmless preview: it replaces live topology and starts fresh pane
processes, so settle running work first.

**Current CLI store mismatch:** `mez snapshot create` sends a live control
request to the selected daemon, whose store is `layouts`. In contrast,
`mez snapshot` and its offline `inspect`, `delete`, `resume`, and
`resume-latest` subcommands read `snapshots`. They therefore do not find layouts
created by that live request. Do not assume a successful create means the
offline resume workflow below can recover it, or move live storage by hand to
hide the mismatch. Use the live layout commands for the `layouts` store; the
offline commands apply only to snapshots already present in `snapshots`.

Current snapshots retain shared
session topology, geometry, names, known pane working directories, a landing
view, and local inter-agent messaging state. Older messaging state without
resolved audience metadata is discarded rather than replayed to a broader
audience. A snapshot does not restore
attached client IDs, layout ownership, client-local focus/history/zoom,
transient presentation, observer authority, event credentials or cursors,
provider credentials, terminal history, agent conversations, live MCP state,
pending approvals, approval grants, or pane processes. Restored sessions begin
with zero attached primaries by default; `--serve
--attach-primary` creates the documented interactive primary during live
restore.

Automatic recovery of durable pane-to-agent bindings requires a matching
session identity. CLI snapshot resume with `--serve` creates a new identity and
does not inherit the original bindings; use `/resume` in the live session to
select a saved conversation explicitly. Same-session startup recovery can
restore matching bindings from the local agent-session store. Those files are
not included in the snapshot: copying a snapshot alone does not carry its
conversations to another machine. If binding metadata is unreadable during
same-session recovery, startup reports a diagnostic and falls back to ordinary
user shells. Check pane surfaces and diagnostics before continuing agent work;
recovered conversation context does not resume an interrupted action.

During matching-session recovery, acknowledged MMP presentation receipts can
restore a message whose original display succeeded but whose log write failed.
The old screen's display flag does not prove that the newly built screen has the
row. Recovery checks exact receipt identities installed by successful history
replay, then installs any retained eligible missing display once. If its durable
write finishes first, display recovery does not append the log again. Original
sender labels and occurrence stamps remain intact; this does not redeliver the
message to agent context or restart a task. Ordinary in-memory rollback retains
the installation evidence belonging to its existing screen.

Snapshots are stored under Mezzanine's user-private configuration area. Offline
snapshot CLI commands use its `snapshots` directory, while live creation and
session layout commands use the separate `layouts` directory. Neither location
is configurable. Treat
snapshot files as sensitive metadata: inspect their paths and titles before
sharing, copying, or backing them up outside your normal private storage
boundary.

The snapshot directory also holds `snapshots.sqlite`, a derived index the
daemon and the snapshot CLI keep for listing, latest selection, and deletion.
The manifests remain the source of truth: a missing index is rebuilt on the
next read, and an older index schema is replaced from those manifests. A newer
schema is rejected rather than silently discarded; use the matching newer
binary or an appropriate backup instead of deleting it to force a downgrade.
For manual index recovery, stop all daemons and CLI writers using that store
and preserve the manifests, payloads, database, and any `-wal`/`-shm` sidecars
before moving the index aside. Do not delete a live SQLite database or its
sidecars to clear a lock. `mez storage export snapshots` prints the latest
winners in the retired `latest.index` shape without creating or migrating the
database.

Use `mez snapshot inspect <snapshot-id>` to inspect saved snapshot metadata.
`mez snapshot resume <snapshot-id>` reconstructs a saved session model without
starting a daemon; add `--serve` to start it as a live foreground daemon.
`resume-latest` offers the same behavior for the newest matching snapshot.
Both restore commands accept `--restart-command`, but use it with `--serve`
when restarted pane processes must remain alive. Without `--serve`, restore is
transient: any restarted process is terminated when the reconstructed model is
serialized and the command exits. A live restore creates fresh panes and shell
processes. It cannot reconnect to processes that exited, and it resets previous
live approvals. If a saved directory cannot be used, Mez falls back to the
user's home directory and reports the recovery state. Review interrupted agent
work before retrying a non-idempotent action.

An internal MMP acceptance, ACK or tracked native metadata reservation must settle
before live snapshot replacement can proceed. The refusal happens before current panes are torn down;
a cancelled observer or generic storage error does not prove the send unaccepted.
A never-issued reservation can be explicitly cancelled, while issued work needs
its original actual commit or qualified noncommit reconciliation. This internal
boundary does not enable general crash-durable native workflow restart.

The internal storage-backed MMP mode can now create host checkpoints containing
verified references to cold originals, with native ownership metadata, without
loading message bodies. These use nested message schema10 and keep payloads in
the original private store. Checkpoint creation can refuse at its finite metadata
limit while retaining all accepted mail. Cancelling its administrative observer
does not suppress the requested checkpoint write.

Schema10 remains unavailable through generic message/session restore; public
metadata marks it unrestorable. A dedicated internal factory now reconstructs
original custody and qualifies native bindings using the actual private active
checkpoint and guarded original journal before publishing sockets, processes or
the actor. It retains the original root throughout startup. This entry requires
trusted whole-session layout input and a scoped active checkpoint of at most
256 KiB. Fresh internal setup now publishes an original physical registration
before acceptance, allowing restart to scan original messages/ACKs without a
manual message checkpoint. Generic factory startup refuses an existing custody
root rather than ignore its mail when layout data lacks message state. Missing,
copied, changed or corrupt original/private evidence refuses startup.
Hosted local assignments use this qualified durable recovery path; canonical
native commit deduplication, bounded recovery/liveness and ingress limits remain
as documented, and this mode is not selected for non-hosted sessions.
A saved store identifier or matching pane/conversation label grants no recovery
or reconnect authority.

## Recover an agent conversation

Agent transcripts, presentation logs, and pane session metadata are persisted
separately from snapshots. Use `/resume` to select a saved conversation,
`/new` to begin without prior conversation context, and `/fork` to open a fresh
pane for a copied conversation branch. After a restart, an active turn that
cannot be reconnected is marked interrupted rather than silently resumed.

The staged root-session budget tests distinguish exhaustion from Stop. Numeric
exhaustion holds new autonomous work for the original root while issued results,
accounting, and required cleanup can still settle. A root is quiescent only
after those obligations are proved settled. Independent roots and human
terminal controls remain available. A sufficient policy revision clears only
the numeric hold; it does not restart interrupted work or replay effects. See
[Providers and models](../agent/providers-and-models.md) for the staged report
and the limits of this coverage. Production session budgets are not enabled.

Ordinary presentation output can be visible before its log write is acknowledged.
If that write fails, the running session keeps the accepted output and can refuse
to rebuild the pane, resume the saved conversation, or fork it from incomplete
history. On stores with recorded writes, background recovery checks the original
destination and exact assigned rows. It can finish a proven partial write or
confirm a completed write whose acknowledgement was lost. Resize can bring
that check forward. After six unsuccessful attempts the output stays in memory
and further ordinary output to that destination can be refused. Legacy stores
can settle an eligible synced write's index but cannot safely retry a torn row.
Restart cannot recover output held only in memory. Recovery never reruns a
command, provider request, steering receipt or peer message.

Keep the complete store together, including extended attributes, the presentation
head, index, compressed segments, tail and any pending records. Do not delete
individual files to clear a refusal. An append need not read old compressed
segments; damage there can first surface when replay or archive reads them.

Automatic saved-session retention in the same Mezzanine process skips the
matching destination while a presentation preview is live or an ordinary
presentation write is unsettled, even if the pane has switched conversations.
Abandoning a preview removes its protection without another write admission;
if the preview is promoted, the write stays protected until that exact write
settles. If retention has already claimed the destination for deletion, a new
write is refused before installation. This protection is not durable across
restart and does not cover explicit deletion, other processes, path aliases,
or replacement of the store root.

During ordinary startup, an existing pending ordinary presentation append
record can repair its original cleartext tail. Startup verifies the original
tail generation, prior history, and exact batch bytes before writing only the
missing part. A mismatched record or a torn tail without a qualifying record
can withhold its saved pane binding without blocking independent bindings.
Startup preserves the original checkpoint and the refused evidence. A retained
startup refusal prevents automatic repair on later launches. This does not
recover memory-only output, acknowledge a runtime write, or rerun agent work.

Active pane-to-conversation bindings now use independent version-1 checkpoints
at `agent-sessions/.active-agent-session-metadata-v1/<session-key>.json`. The
key is derived from the Mezzanine session ID, not a conversation title or path.
Private locks wait at most two seconds; publication uses exclusive staging and
file/directory synchronization. A checkpoint stores validated binding rows, not
a duplicate transcript. An empty checkpoint deliberately means no bindings.

Active binding rows now use version8 within that version1 checkpoint envelope.
They preserve the actual shell's native message incarnation as descriptive UUID
bytes. Independently binding the same conversation produces a different value;
exact rollback preserves the original. Older supported rows retain an unknown
incarnation during migration. Invalid epochs, unknown versions and ambiguous
columns are refused.

Generic transcript and conversation restore still create a fresh live identity.
Saved bytes cannot establish original message ownership or reconnect authority;
only the dedicated internal original-store/private-context factory can qualify
the original epoch for its exact provisional runtime. Generic restore never
uses that capability. An
older writer cannot safely downgrade a checkpoint containing these newer rows.

The older shared `active-agent-sessions.tsv` is a read-only migration source for
new versions. New writers never touch it or `active-agent-sessions.tmp`, so an
older running daemon need not be stopped merely to protect new checkpoints from
its uncoordinated writes. This does **not** fix old writers racing each other,
make one Mezzanine session jointly ownable by two daemons, or make an older build
able to restore the new format. Avoid downgrade restoration of active bindings
written by the newer version. Durable conversation payloads remain separate.

First import checks a bounded snapshot and fails if it observes source changes.
For the specific corruption consisting of otherwise-valid legacy records plus
one final standalone `]`, Mez first preserves every original byte privately at
`.active-agent-session-metadata-v1/legacy-<digest>.tsv`, then imports the valid
bindings into their session checkpoint and reports the source/backup and line.
The older daemon's source file is **left unchanged**. Do not post these backups:
they contain the original private metadata. Arbitrary damaged records, unsafe
nodes and newer unsupported formats are not silently ignored; the diagnostic
names the file/row and version/field count without exposing the rejected text.
Already-authoritative scoped checkpoints do not consult a subsequently damaged
legacy index or another session's checkpoint.

Recovery and publication errors are not proof that no data was written. Before
rename, old checkpoint authority and sidecar rollback are preserved. An error
after rename retains consistent sidecars and reports uncertain durability;
retrying checkpoint persistence never re-executes provider or action work.
If the source is changing, retry after that writer settles rather than deleting
the index. For other corruption, preserve the files and diagnostic for reviewed
recovery; do not erase all bindings or edit the shared file under active writers.

Saved-conversation discovery metadata is indexed in
`agent-sessions/catalog.sqlite3` under Mezzanine's user-private configuration
area. Transcript and presentation payloads remain in their existing session
directories; the catalog does not replace or contain conversation content.

The first startup after this catalog is introduced performs a one-time import
of existing session metadata and leaves all existing payloads and sidecars in
place. Later healthy startups validate the catalog without scanning every saved
session. If the database is missing or SQLite identifies it as corrupt,
Mezzanine rebuilds it from retained session files and keeps the previous
database as `.catalog.sqlite3.backup`. A catalog created by a newer Mezzanine
schema is not overwritten or downgraded; startup reports the incompatibility so
the newer data remains intact.

Conversation payloads are written before their catalog updates. If a catalog
write fails, preserve those files and use the recovery commands below instead
of deleting the conversation. An interrupted transcript write can leave only
a durable prefix; queued history may be lost if the process exits before
persistence accepts it. Startup reconciles retained recovery receipts and
rejects conflicting history rather than blindly appending it. A failed
checkpoint or write is not proof that no data was saved, nor that all displayed
history is durable.

The interactive resume picker pages through bounded metadata. Open `i` for a
bounded recent transcript preview of the selected conversation; listing alone
does not load its full transcript.

Treat `catalog.sqlite3`, its `-wal` and `-shm` files, migration markers, and
backups as sensitive metadata. Do not remove transcript directories or legacy
sidecars as part of catalog recovery: they are the reconstruction source.

Use `mez session-catalog status` for a bounded, read-only health report. It
shows schema and integrity state, indexed row count, migration-marker and lock
state, retained backup or rebuild-temporary files, process-local operation
counters, and an actionable diagnostic without prompt content. Status does not
create a missing catalog or enumerate session directories.

Use `mez session-catalog rebuild` only when status recommends recovery or an
operator intentionally wants full reconciliation. Rebuild is the explicit
full-session scan: it waits a bounded time for catalog ownership, rebuilds a
verified temporary database, retains the previous database as
`.catalog.sqlite3.backup`, and cleans failed temporary SQLite files. It refuses
to replace a readable future schema. Keep `named-sessions.json`, `summary.json`,
and `metadata.json`; they remain rollback and rebuild inputs for this catalog
version, and compatibility name writes remain enabled.

Before manual recovery or backup, stop all hosts, session daemons, and CLI
writers using the same configuration root so storage is not changing. Preserve
the payload directories together with metadata, recovery receipts, and SQLite
sidecars. Do not delete a live database's `-wal` or `-shm`
files to clear a lock. A readable newer schema requires the matching newer
Mezzanine version, not forced deletion or downgrade. Recheck catalog status
after recovery and inspect the interrupted conversation before continuing work.

### Revalidate a refused saved conversation

If ordinary startup withheld a conversation, stop all writers sharing its
configuration root. Back up the original `agent-sessions` store as a unit,
including the RAW archive, row-origin database and SQLite sidecars, exact append
receipts, presentation files, and the active and preserved checkpoints. Repair
from the original evidence; do not synthesize missing rows, change checkpoint
counts, or remove files from either `.startup-refusals-v1` or
`.startup-refusal-obligations-v1`. A catalog rebuild alone cannot release the
refusal.

Use the original Mezzanine session ID, the exact conversation ID, and the
lowercase digest suffix of that refusal's `startup-refusal-<session-key>-<sha256>.json`
backup (reported in the startup diagnostic):

```sh
mez session-catalog revalidate '$1' CONVERSATION_ID CHECKPOINT_SHA256
```

Run this with the same configuration root as the original store. The command
checks one ordinary root and can finish exact ordinary append receipts, but
will not accept an insufficient suffix, missing committed identity, an unbound
legacy refusal, or a different checkpoint. Native and dependent-child recovery
remain separate. If interrupted, rerun with the same identifiers; do not edit
the refusal state. On success, start the daemon and use `/resume CONVERSATION_ID`.
If the saved conversation is shorter than a current checkpoint or has an
unsettled suffix, recover it in the owning session before attempting `/resume`
from another session. The destination will not replay that suffix for you.
The operation does not recreate pane bindings, restart the failed turn or loop,
or rerun provider or action work. Verified prefix rows cannot be edited in place,
and deleting individual rows would resequence the history and invalidate its
occurrence identity, so it is refused. If the original evidence cannot be
recovered, keep the refused history for inspection and use `/new`.

Named active sessions participate in the configured age and count retention
policy. Automatic retention skips destinations with live presentation custody
as described above; unrelated eligible sessions can still expire. Archive a
session to preserve it outside active retention. Archives are
stored beneath `agent-sessions/archived` as private tar+zstd payloads with
bounded metadata sidecars; healthy startup reads only interrupted-operation
recovery journals, while explicit catalog rebuild may enumerate sidecars
without decompressing every archive.

The `/resume` pager is active-only and scoped to the current Git project by
default: directories within the same nearest `.git` root share a project key.
Each separate worktree or nested repository has its own root and project key;
sharing a Git common directory does not merge their saved-session lists.
Outside Git, each canonical directory is its own project. Use `a`
to toggle all projects, `r` for the archived-only view, `A` to archive or
restore the selected row, and Enter to restore and then resume an archived
row. The Directory column and direct resume retain the saved working directory,
not the project root. Archive and restore run on the persistence worker, so
the pager remains responsive and reports completion or failure in place.

## Related pages

- [Sessions and panes](../using-mezzanine/sessions-and-panes.md)
- [Context and continuity](../agent/context-and-continuity.md)
- [Troubleshooting](troubleshooting.md)
- [Normative persistence contract](../../SPEC.md#19-detach-reattach-snapshots-and-persistence)

## Next step

Use [Cache status and diagnostics](cache-status-and-diagnostics.md) when a
running agent's context or provider behavior needs inspection.
